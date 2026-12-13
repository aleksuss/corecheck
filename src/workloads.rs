//! The verified workloads.
//!
//! A workload is a list of units. A unit is a deterministic computation: it checks its own
//! result where the right answer is known (a copy equals its source, decompressed data equals
//! the original) and returns a digest of everything it has produced. The digests of the
//! tested CPU are compared with the digests of the reference CPUs.
//!
//! The workloads repeat what the crashed service did on the failing core: copying and
//! comparing of large buffers, LZ4 and zstd with checksums, parsing and writing of JSON
//! documents of the size of a NEAR block, hashing, and an ordered map with 32-byte keys.

use crate::simd;
use crate::util::{combine, difference, digest, Rng};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use sha3::Sha3_256;
use std::collections::BTreeMap;
use std::io::{self, Write as _};
use std::path::PathBuf;
use std::rc::Rc;

pub trait Workload {
    fn name(&self) -> &'static str;

    fn units(&self) -> usize;

    /// Runs the unit. Returns the digest of its results, or the description of a result
    /// which is certainly wrong.
    fn run(&mut self, unit: usize) -> Result<u64, String>;
}

/// What a worker is asked to run besides the workloads which are always run.
#[derive(Default)]
pub struct BuildOptions {
    /// The directory for the database of the `memtable` workload, which is run if it is set.
    pub memtable_dir: Option<PathBuf>,
}

/// Builds the workloads. The data depends on the seed only.
pub fn build(seed: u64, options: &BuildOptions) -> Result<Vec<Box<dyn Workload>>, String> {
    let corpus = Rc::new(Corpus::new(seed));
    let mut workloads: Vec<Box<dyn Workload>> = vec![
        Box::new(Memory::new(seed)),
        Box::new(Lz4::new(corpus.clone())?),
        Box::new(Zstd::new(corpus.clone())?),
        Box::new(Json { corpus }),
        Box::new(Hash::new(seed)?),
        Box::new(OrderedMap { seed }),
    ];

    if let Some(directory) = &options.memtable_dir {
        workloads.push(crate::memtable::build(seed, directory)?);
    }

    Ok(workloads)
}

// ---------------------------------------------------------------------------------------
// The documents
// ---------------------------------------------------------------------------------------

const BASE58: &[u8] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
const BASE64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const HEX: &[u8] = b"0123456789abcdef";
const COSTS: [&str; 8] = [
    "BASE",
    "CONTRACT_LOADING_BASE",
    "CONTRACT_LOADING_BYTES",
    "READ_CACHED_TRIE_NODE",
    "STORAGE_READ_BASE",
    "TOUCHING_TRIE_NODE",
    "WASM_INSTRUCTION",
    "WRITE_MEMORY_BYTE",
];
/// The sizes of the documents. The JSON of a block of the service was 0.6-2.9 MB; the
/// small documents give units which fit into a short burst of work.
const DOCUMENT_SIZES: [usize; 7] = [
    8_000, 40_000, 200_000, 700_000, 1_400_000, 2_000_000, 2_900_000,
];
const SHARDS: usize = 6;

/// JSON documents shaped like the blocks the service decodes.
struct Corpus {
    documents: Vec<Vec<u8>>,
}

impl Corpus {
    fn new(seed: u64) -> Self {
        let mut rng = Rng::new(seed ^ 0xc0_4b05);
        let documents = DOCUMENT_SIZES
            .iter()
            .map(|size| block_document(&mut rng, *size))
            .collect();

        Self { documents }
    }
}

fn hash_string(rng: &mut Rng) -> String {
    rng.string(BASE58, 44)
}

/// A document of about `target` bytes. It is the canonical output of `serde_json`, so parsing
/// and writing it gives the same bytes.
fn block_document(rng: &mut Rng, target: usize) -> Vec<u8> {
    let mut size = 0;
    // Arguments repeat in real blocks, which is what makes them compressible.
    let mut pool: Vec<String> = Vec::new();
    let mut transactions: Vec<Vec<Value>> = vec![Vec::new(); SHARDS];
    let mut outcomes: Vec<Vec<Value>> = vec![Vec::new(); SHARDS];

    while size < target {
        let args = if !pool.is_empty() && rng.below(100) < 60 {
            pool[rng.below(pool.len())].clone()
        } else {
            let len = rng.range(200, 4000);
            let args = rng.string(BASE64, len);
            if pool.len() < 48 {
                pool.push(args.clone());
            }
            args
        };
        let costs = rng.range(2, 8);
        let gas_profile: Vec<Value> = (0..costs)
            .map(|_| {
                json!({
                    "cost": COSTS[rng.below(COSTS.len())],
                    "cost_category": "WASM_HOST_COST",
                    "gas_used": (rng.next() >> 24).to_string(),
                })
            })
            .collect();
        let receipt_id = hash_string(rng);
        let block_hash = hash_string(rng);
        let next_receipt_id = hash_string(rng);
        let value = rng.string(BASE64, 64);
        let signer = rng.string(HEX, 64);
        let gas_burnt = rng.next() >> 20;
        let tokens_burnt = (rng.next() >> 8).to_string();
        let shard = rng.below(SHARDS);

        size += args.len() + 700 + costs * 90;
        outcomes[shard].push(json!({
            "execution_outcome": {
                "block_hash": block_hash,
                "id": receipt_id,
                "outcome": {
                    "executor_id": "aurora",
                    "gas_burnt": gas_burnt,
                    "logs": [],
                    "metadata": { "gas_profile": gas_profile, "version": 3 },
                    "receipt_ids": [next_receipt_id],
                    "status": { "SuccessValue": value },
                    "tokens_burnt": tokens_burnt,
                },
                "proof": [],
            },
            "receipt": {
                "predecessor_id": "relay.aurora",
                "receipt": {
                    "Action": {
                        "actions": [{
                            "FunctionCall": {
                                "args": args,
                                "deposit": "0",
                                "gas": 300_000_000_000_000u64,
                                "method_name": "submit",
                            }
                        }],
                        "gas_price": "100000000",
                        "signer_id": signer,
                    }
                },
                "receipt_id": receipt_id,
                "receiver_id": "aurora",
            },
        }));

        if rng.below(5) == 0 {
            let hash = hash_string(rng);
            let converted = hash_string(rng);
            let signer = rng.string(HEX, 64);

            size += 400;
            transactions[shard].push(json!({
                "outcome": {
                    "execution_outcome": {
                        "id": hash,
                        "outcome": {
                            "receipt_ids": [converted],
                            "status": { "SuccessReceiptId": converted },
                        },
                    }
                },
                "transaction": {
                    "hash": hash,
                    "receiver_id": "aurora",
                    "signer_id": signer,
                },
            }));
        }
    }

    let height = 167_000_000 + (rng.next() % 1_000_000);
    let shards: Vec<Value> = transactions
        .into_iter()
        .zip(outcomes)
        .enumerate()
        .map(|(shard_id, (transactions, outcomes))| {
            json!({
                "chunk": { "transactions": transactions },
                "receipt_execution_outcomes": outcomes,
                "shard_id": shard_id,
            })
        })
        .collect();
    let document = json!({
        "block": {
            "author": "validator.poolv1.near",
            "header": {
                "hash": hash_string(rng),
                "height": height,
                "prev_hash": hash_string(rng),
                "prev_height": height - 1,
                "timestamp": 1_765_000_000_000_000_000u64 + (rng.next() >> 34),
            },
        },
        "shards": shards,
    });

    serde_json::to_vec(&document).expect("a JSON value is always serialized")
}

// ---------------------------------------------------------------------------------------
// Memory: copy and compare of large buffers
// ---------------------------------------------------------------------------------------

/// Larger than the caches of a core, like the buffers of the blocks.
const MEMORY_SIZE: usize = 32 << 20;
const MEMORY_UNITS: usize = 9;

struct Memory {
    seed: u64,
    src: Vec<u8>,
    dst: Vec<u8>,
}

impl Memory {
    fn new(seed: u64) -> Self {
        let mut src = vec![0; MEMORY_SIZE];
        Rng::new(seed ^ 0x3e30).fill(&mut src);

        Self {
            seed,
            src,
            dst: vec![0; MEMORY_SIZE],
        }
    }

    /// Checks a copy with two independent comparisons.
    fn verify(what: &str, got: &[u8], expected: &[u8]) -> Result<(), String> {
        let vector = simd::first_difference(got, expected);
        let scan = got.iter().zip(expected).position(|(g, e)| g != e);

        match (vector, scan) {
            (None, None) => Ok(()),
            (_, Some(_)) => Err(difference(what, got, expected).unwrap_or_else(|| {
                format!("{what}: a scan found a difference which a second scan doesn't find")
            })),
            (Some(offset), None) => Err(format!(
                "{what}: the vector compare reported a difference at offset {offset}, \
                 but a byte-by-byte scan finds none"
            )),
        }
    }

    /// Flips single bits of the copy and checks that `find` reports exactly these bytes.
    fn probe(
        &mut self,
        unit: usize,
        probes: usize,
        what: &str,
        find: fn(&[u8], &[u8]) -> Option<usize>,
    ) -> Result<u64, String> {
        self.dst.copy_from_slice(&self.src);

        let mut rng = Rng::new(self.seed ^ (unit as u64).wrapping_mul(0x9e37_79b9));
        let mut found = Vec::with_capacity(probes + 1);

        for _ in 0..probes {
            let position = rng.below(MEMORY_SIZE);
            let bit = 1u8 << rng.below(8);

            self.dst[position] ^= bit;
            let reported = find(&self.dst, &self.src);
            self.dst[position] ^= bit;

            if reported != Some(position) {
                return Err(format!(
                    "{what}: one bit was flipped at offset {position}, \
                     but the reported offset of the difference is {reported:?}"
                ));
            }
            found.push(position as u64);
        }
        if let Some(offset) = find(&self.dst, &self.src) {
            return Err(format!(
                "{what}: equal buffers are reported as different at offset {offset}"
            ));
        }
        found.push(digest(&self.dst));

        Ok(combine(&found))
    }
}

/// The comparison of the libc: `memcmp` for the answer, a scan for the position.
fn libc_first_difference(a: &[u8], b: &[u8]) -> Option<usize> {
    if a == b {
        None
    } else {
        // `usize::MAX` if `memcmp` reports a difference which doesn't exist.
        Some(
            a.iter()
                .zip(b)
                .position(|(x, y)| x != y)
                .unwrap_or(usize::MAX),
        )
    }
}

impl Workload for Memory {
    fn name(&self) -> &'static str {
        "memory"
    }

    fn units(&self) -> usize {
        MEMORY_UNITS
    }

    fn run(&mut self, unit: usize) -> Result<u64, String> {
        match unit {
            0 => {
                simd::copy(&mut self.dst, &self.src);
                Self::verify("the vector copy", &self.dst, &self.src)?;
            }
            1 => {
                // Unaligned source and destination.
                let len = MEMORY_SIZE - 4096;
                simd::copy(&mut self.dst[3..3 + len], &self.src[1..1 + len]);
                Self::verify(
                    "the unaligned vector copy",
                    &self.dst[3..3 + len],
                    &self.src[1..1 + len],
                )?;
                return Ok(combine(&[1, digest(&self.dst[3..3 + len])]));
            }
            2 => {
                simd::copy_string_op(&mut self.dst, &self.src);
                Self::verify("the `rep movsb` copy", &self.dst, &self.src)?;
            }
            3 => {
                self.dst.copy_from_slice(&self.src);
                Self::verify("the libc copy", &self.dst, &self.src)?;
            }
            4 => return self.probe(unit, 24, "the vector compare", simd::first_difference),
            5 => return self.probe(unit, 12, "the libc compare", libc_first_difference),
            // Short units: copies of a part of the buffer.
            6..=8 => {
                let (len, what): (usize, &str) = match unit {
                    6 => (64 << 10, "the short vector copy"),
                    7 => (1 << 20, "the short `rep movsb` copy"),
                    _ => (256 << 10, "the short libc copy"),
                };
                let from = unit * 4097;
                let to = unit * 8191 + 5;
                let (src, dst) = (&self.src[from..from + len], &mut self.dst[to..to + len]);

                match unit {
                    6 => simd::copy(dst, src),
                    7 => simd::copy_string_op(dst, src),
                    _ => dst.copy_from_slice(src),
                }
                Self::verify(what, dst, src)?;
                return Ok(combine(&[unit as u64, digest(dst)]));
            }
            _ => unreachable!("the memory workload has {MEMORY_UNITS} units"),
        }

        Ok(combine(&[unit as u64, digest(&self.dst)]))
    }
}

// ---------------------------------------------------------------------------------------
// LZ4 frames, as the service receives the blocks
// ---------------------------------------------------------------------------------------

struct Lz4 {
    corpus: Rc<Corpus>,
    frames: Vec<Vec<u8>>,
}

fn lz4_compress(data: &[u8], variant: usize) -> io::Result<Vec<u8>> {
    let block_size = [
        lz4::BlockSize::Max64KB,
        lz4::BlockSize::Max256KB,
        lz4::BlockSize::Max1MB,
        lz4::BlockSize::Max4MB,
    ][variant % 4]
        .clone();
    let mut encoder = lz4::EncoderBuilder::new()
        .block_mode(lz4::BlockMode::Linked)
        .checksum(lz4::ContentChecksum::ChecksumEnabled)
        .block_size(block_size)
        .level(1)
        .build(Vec::new())?;

    encoder.write_all(data)?;
    let (compressed, result) = encoder.finish();
    result?;

    Ok(compressed)
}

/// The decoder of the service, `decompress` of `src/block/bus_message.rs`.
fn lz4_decompress(compressed: &[u8]) -> io::Result<Vec<u8>> {
    let mut decompressed = Vec::with_capacity(compressed.len().saturating_mul(10));
    let mut decoder = lz4::Decoder::new(compressed)?;

    io::copy(&mut decoder, &mut decompressed)?;
    decoder.finish().1?;

    Ok(decompressed)
}

impl Lz4 {
    fn new(corpus: Rc<Corpus>) -> Result<Self, String> {
        let frames = corpus
            .documents
            .iter()
            .enumerate()
            .map(|(index, document)| lz4_compress(document, index))
            .collect::<io::Result<_>>()
            .map_err(|e| format!("lz4: the compressor failed: {e}"))?;

        Ok(Self { corpus, frames })
    }
}

impl Workload for Lz4 {
    fn name(&self) -> &'static str {
        "lz4"
    }

    /// Every document is decoded, and compressed again and decoded.
    fn units(&self) -> usize {
        self.frames.len() * 2
    }

    fn run(&mut self, unit: usize) -> Result<u64, String> {
        let index = unit % self.frames.len();
        let document = &self.corpus.documents[index];
        let frame = &self.frames[index];

        if unit >= self.frames.len() {
            let again =
                lz4_compress(document, index).map_err(|e| format!("the compressor failed: {e}"))?;
            if let Some(text) = difference("the compressed frame", &again, frame) {
                return Err(text);
            }
        }
        // The frame has a checksum of the content, which the decoder verifies.
        let decoded = lz4_decompress(frame)
            .map_err(|e| format!("the decoder rejected a valid frame: {e}"))?;
        if let Some(text) = difference("the decompressed data", &decoded, document) {
            return Err(text);
        }

        Ok(combine(&[digest(&decoded), digest(frame)]))
    }
}

// ---------------------------------------------------------------------------------------
// zstd, as RocksDB compresses and reads the blocks of its files
// ---------------------------------------------------------------------------------------

/// The default level of zstd in RocksDB.
const ZSTD_LEVEL: i32 = 3;

struct Zstd {
    corpus: Rc<Corpus>,
    frames: Vec<Vec<u8>>,
    compressor: zstd::bulk::Compressor<'static>,
    decompressor: zstd::bulk::Decompressor<'static>,
}

impl Zstd {
    fn new(corpus: Rc<Corpus>) -> Result<Self, String> {
        let error = |e: io::Error| format!("zstd: {e}");
        let mut compressor = zstd::bulk::Compressor::new(ZSTD_LEVEL).map_err(error)?;
        compressor
            .set_parameter(zstd::zstd_safe::CParameter::ChecksumFlag(true))
            .map_err(error)?;
        let decompressor = zstd::bulk::Decompressor::new().map_err(error)?;
        let frames = corpus
            .documents
            .iter()
            .map(|document| compressor.compress(document))
            .collect::<io::Result<_>>()
            .map_err(error)?;

        Ok(Self {
            corpus,
            frames,
            compressor,
            decompressor,
        })
    }
}

impl Workload for Zstd {
    fn name(&self) -> &'static str {
        "zstd"
    }

    /// Every document is decoded, and compressed again and decoded.
    fn units(&self) -> usize {
        self.frames.len() * 2
    }

    fn run(&mut self, unit: usize) -> Result<u64, String> {
        let index = unit % self.frames.len();
        let document = &self.corpus.documents[index];
        let frame = &self.frames[index];

        if unit >= self.frames.len() {
            let again = self
                .compressor
                .compress(document)
                .map_err(|e| format!("the compressor failed: {e}"))?;
            if let Some(text) = difference("the compressed frame", &again, frame) {
                return Err(text);
            }
        }
        // The frame has a checksum of the content, which the decoder verifies.
        let decoded = self
            .decompressor
            .decompress(frame, document.len())
            .map_err(|e| format!("the decoder rejected a valid frame: {e}"))?;
        if let Some(text) = difference("the decompressed data", &decoded, document) {
            return Err(text);
        }

        Ok(combine(&[digest(&decoded), digest(frame)]))
    }
}

// ---------------------------------------------------------------------------------------
// JSON: parse a document and write it back
// ---------------------------------------------------------------------------------------

struct Json {
    corpus: Rc<Corpus>,
}

impl Workload for Json {
    fn name(&self) -> &'static str {
        "json"
    }

    fn units(&self) -> usize {
        self.corpus.documents.len()
    }

    fn run(&mut self, unit: usize) -> Result<u64, String> {
        let document = &self.corpus.documents[unit];
        let value: Value = serde_json::from_slice(document)
            .map_err(|e| format!("a valid document isn't parsed: {e}"))?;
        let written =
            serde_json::to_vec(&value).map_err(|e| format!("a value isn't written: {e}"))?;

        if let Some(text) = difference("the document written back", &written, document) {
            return Err(text);
        }

        Ok(digest(&written))
    }
}

// ---------------------------------------------------------------------------------------
// Hashes
// ---------------------------------------------------------------------------------------

const HASH_SIZE: usize = 4 << 20;
const HASH_UNITS: usize = 12;
/// The lengths of the data of the last units, which are short.
const HASH_SHORT: [usize; 4] = [1024, 4096, 65_536, 524_288];
/// SHA-256 and SHA3-256 of "abc" from the standards (FIPS 180-4, FIPS 202).
const SHA256_ABC: [u8; 32] = [
    0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae, 0x22, 0x23,
    0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61, 0xf2, 0x00, 0x15, 0xad,
];
const SHA3_256_ABC: [u8; 32] = [
    0x3a, 0x98, 0x5d, 0xa7, 0x4f, 0xe2, 0x25, 0xb2, 0x04, 0x5c, 0x17, 0x2d, 0x6b, 0xd3, 0x90, 0xbd,
    0x85, 0x5f, 0x08, 0x6e, 0x3e, 0x9d, 0x52, 0x5b, 0x46, 0xbf, 0xe2, 0x45, 0x11, 0x43, 0x15, 0x32,
];

struct Hash {
    data: Vec<u8>,
    /// The offset and the length of the data of a unit.
    ranges: Vec<(usize, usize)>,
}

type HashFunction = fn(&[u8]) -> [u8; 32];

fn sha256(data: &[u8]) -> [u8; 32] {
    let mut hash = [0; 32];
    hash.copy_from_slice(Sha256::digest(data).as_slice());
    hash
}

fn sha3_256(data: &[u8]) -> [u8; 32] {
    let mut hash = [0; 32];
    hash.copy_from_slice(Sha3_256::digest(data).as_slice());
    hash
}

impl Hash {
    fn new(seed: u64) -> Result<Self, String> {
        // The implementations themselves are checked against the standards, so a wrong
        // answer can't come from the reference.
        if sha256(b"abc") != SHA256_ABC {
            return Err("hash: SHA-256 of \"abc\" differs from the value of FIPS 180-4".into());
        }
        if sha3_256(b"abc") != SHA3_256_ABC {
            return Err("hash: SHA3-256 of \"abc\" differs from the value of FIPS 202".into());
        }

        let mut rng = Rng::new(seed ^ 0x4a54);
        let mut data = vec![0; HASH_SIZE];
        rng.fill(&mut data);
        let mut ranges: Vec<(usize, usize)> = (HASH_SHORT.len()..HASH_UNITS)
            .map(|_| {
                let offset = rng.below(4096);
                (offset, HASH_SIZE - offset - rng.below(4096))
            })
            .collect();
        ranges.extend(HASH_SHORT.map(|len| (rng.below(HASH_SIZE - len), len)));

        Ok(Self { data, ranges })
    }
}

impl Workload for Hash {
    fn name(&self) -> &'static str {
        "hash"
    }

    fn units(&self) -> usize {
        HASH_UNITS
    }

    fn run(&mut self, unit: usize) -> Result<u64, String> {
        let (offset, len) = self.ranges[unit];
        let data = &self.data[offset..offset + len];
        let (name, hash): (_, HashFunction) = if unit % 2 == 0 {
            ("SHA-256", sha256)
        } else {
            ("SHA3-256", sha3_256)
        };
        let first = hash(data);
        let second = hash(data);

        if first != second {
            return Err(format!(
                "{name} of the same {len} bytes was computed twice with different results: \
                 {} and {}",
                hex(&first),
                hex(&second)
            ));
        }

        Ok(digest(&first))
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

// ---------------------------------------------------------------------------------------
// An ordered map with 32-byte keys, like the memtable of RocksDB with the receipts
// ---------------------------------------------------------------------------------------

/// The number of the keys of a unit. The last units are short.
const MAP_KEYS: [usize; 5] = [60_000, 60_000, 60_000, 2_000, 200];

struct OrderedMap {
    seed: u64,
}

impl Workload for OrderedMap {
    fn name(&self) -> &'static str {
        "ordered-map"
    }

    fn units(&self) -> usize {
        MAP_KEYS.len()
    }

    fn run(&mut self, unit: usize) -> Result<u64, String> {
        let count = MAP_KEYS[unit];
        let mut rng = Rng::new(self.seed ^ (unit as u64 + 1).wrapping_mul(0x51_7cc1));
        let keys: Vec<[u8; 32]> = (0..count)
            .map(|_| {
                let mut key = [0; 32];
                rng.fill(&mut key);
                key
            })
            .collect();
        let mut map = BTreeMap::new();

        for (index, key) in keys.iter().enumerate() {
            map.insert(*key, index as u64);
        }

        let mut sum = 0u64;
        for step in 0..count {
            let index = (step * 7919) % count;
            match map.get(&keys[index]) {
                Some(value) if *value == index as u64 => {
                    sum = (sum ^ *value)
                        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
                        .rotate_left(7);
                }
                Some(value) => {
                    return Err(format!(
                        "the key {index} is stored with the value {index}, but {value} is read"
                    ));
                }
                None => return Err(format!("the stored key {index} isn't found")),
            }
        }
        for (index, key) in keys.iter().enumerate().step_by(10) {
            if map.remove(key).is_none() {
                return Err(format!("the stored key {index} can't be removed"));
            }
        }

        let expected = count - count.div_ceil(10);
        if map.len() != expected {
            return Err(format!(
                "the map has {} keys instead of {expected}",
                map.len()
            ));
        }

        let mut bytes = Vec::with_capacity(map.len() * 40);
        let mut previous: Option<&[u8; 32]> = None;
        for (key, value) in &map {
            if previous.is_some_and(|previous| previous >= key) {
                return Err("the keys of the map are out of order".into());
            }
            previous = Some(key);
            bytes.extend_from_slice(key);
            bytes.extend_from_slice(&value.to_le_bytes());
        }

        Ok(combine(&[digest(&bytes), sum]))
    }
}

#[cfg(test)]
mod tests {
    use super::{build, BuildOptions, Corpus, Json, Lz4, Memory, Workload, Zstd, MEMORY_SIZE};
    use serde_json::Value;
    use std::rc::Rc;

    fn digests(seed: u64) -> Vec<(String, usize, u64)> {
        let mut workloads = build(seed, &BuildOptions::default()).unwrap();
        let mut digests = Vec::new();

        for workload in &mut workloads {
            for unit in 0..workload.units() {
                let digest = workload
                    .run(unit)
                    .unwrap_or_else(|e| panic!("{} unit {unit}: {e}", workload.name()));
                digests.push((workload.name().to_owned(), unit, digest));
            }
        }

        digests
    }

    /// The reference of one process is valid for another one, and the units can be repeated.
    #[test]
    fn digests_depend_on_the_seed_only() {
        let first = digests(1);

        assert_eq!(first, digests(1));
        assert_eq!(first.len(), 9 + 14 + 14 + 7 + 12 + 5);

        let mut workloads = build(1, &BuildOptions::default()).unwrap();
        for _ in 0..2 {
            for workload in &mut workloads {
                for unit in (0..workload.units()).rev() {
                    let expected = first
                        .iter()
                        .find(|(name, u, _)| name == workload.name() && *u == unit)
                        .unwrap()
                        .2;
                    assert_eq!(workload.run(unit).unwrap(), expected, "{}", workload.name());
                }
            }
        }

        let other = digests(2);
        for (a, b) in first.iter().zip(&other) {
            assert_ne!(a.2, b.2, "{} unit {}", a.0, a.1);
        }
    }

    #[test]
    fn documents_look_like_blocks() {
        let corpus = Corpus::new(5);

        assert_eq!(corpus.documents.len(), 7);
        for (document, size) in corpus.documents.iter().zip(super::DOCUMENT_SIZES) {
            assert!(
                document.len() >= size && document.len() < size * 5 / 4 + 8_000,
                "{}",
                document.len()
            );

            let value: Value = serde_json::from_slice(document).unwrap();
            assert!(value["block"]["header"]["height"].is_u64());
            assert_eq!(value["shards"].as_array().unwrap().len(), 6);
        }
    }

    /// A damaged byte of the input is what a wrong result of the CPU looks like.
    #[test]
    fn damaged_data_is_detected() {
        let corpus = Rc::new(Corpus::new(1));

        let mut lz4 = Lz4::new(corpus.clone()).unwrap();
        let middle = lz4.frames[1].len() / 2;
        lz4.frames[1][middle] ^= 0x04;
        assert!(lz4.run(1).is_err());
        assert!(lz4.run(0).is_ok());

        let mut zstd = Zstd::new(corpus.clone()).unwrap();
        let middle = zstd.frames[2].len() / 2;
        zstd.frames[2][middle] ^= 0x04;
        let error = zstd.run(2).unwrap_err();
        assert!(
            error.contains("decoder") || error.contains("differ"),
            "{error}"
        );

        // A quote inside a string: the error the service logged.
        let mut damaged = Corpus::new(1);
        let position = damaged.documents[0]
            .windows(8)
            .position(|window| window == b"\"args\":\"")
            .unwrap()
            + 40;
        damaged.documents[0][position] = b'"';
        let mut json = Json {
            corpus: Rc::new(damaged),
        };
        let error = json.run(0).unwrap_err();
        assert!(error.contains("expected `,` or `}`"), "{error}");
        assert!(json.run(1).is_ok());
    }

    #[test]
    fn damaged_memory_is_detected() {
        let mut memory = Memory::new(1);
        let clean = memory.run(0).unwrap();

        // The source differs from the one of the reference: the digest changes.
        memory.src[MEMORY_SIZE / 3] ^= 1;
        assert_ne!(memory.run(0).unwrap(), clean);
        memory.src[MEMORY_SIZE / 3] ^= 1;
        assert_eq!(memory.run(0).unwrap(), clean);

        let error = Memory::verify("the copy", &[1, 2, 3, 4], &[1, 2, 7, 4]).unwrap_err();
        assert!(
            error.contains("offset 2: expected 0x07, got 0x03"),
            "{error}"
        );
    }
}
