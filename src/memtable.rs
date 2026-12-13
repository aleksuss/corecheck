//! The `memtable` workload: real writes and reads of RocksDB.
//!
//! Most of the crashes of the service were in the memtable of RocksDB (the skip list and the
//! comparison of its 32-byte keys), and its data errors were in blocks of the files, which
//! are compressed with zstd. This workload runs the same code: batches of `put`, reads from
//! the memtable and from flushed files, a batched read, an iterator and a compaction.
//!
//! The database is opened by the worker after it is bound to its CPU, so the flush and
//! compaction threads of RocksDB inherit the binding and run on the tested CPU as well.
//!
//! RocksDB is a large C++ dependency, so the workload is compiled only with the `rocksdb`
//! feature.

use crate::workloads::Workload;
use std::path::Path;

/// Whether the workload is compiled into this binary.
pub const AVAILABLE: bool = cfg!(feature = "rocksdb");

#[cfg(not(feature = "rocksdb"))]
pub fn build(_seed: u64, _directory: &Path) -> Result<Box<dyn Workload>, String> {
    Err(
        "this binary is built without RocksDB: build it with `--features rocksdb`, \
         see the README"
            .into(),
    )
}

#[cfg(feature = "rocksdb")]
pub fn build(seed: u64, directory: &Path) -> Result<Box<dyn Workload>, String> {
    real::Memtable::open(seed, directory).map(|workload| Box::new(workload) as Box<dyn Workload>)
}

#[cfg(feature = "rocksdb")]
mod real {
    use crate::util::{combine, difference, digest, Rng};
    use crate::workloads::Workload;
    use rocksdb::{
        BlockBasedOptions, Cache, ColumnFamilyDescriptor, DBCompressionType, IteratorMode, Options,
        WriteBatch, DB,
    };
    use std::path::{Path, PathBuf};

    /// The column family of the service with the 32-byte keys.
    const COLUMN_FAMILY: &str = "receipt_cache";
    const KEYS: usize = 4000;
    /// The writes of a unit are split into batches, like the blocks of the service.
    const BATCH: usize = 500;
    const UNITS: usize = 4;

    pub struct Memtable {
        seed: u64,
        directory: PathBuf,
        /// `None` only while the workload is dropped.
        db: Option<DB>,
    }

    impl Memtable {
        pub fn open(seed: u64, directory: &Path) -> Result<Self, String> {
            // A database left by a crashed worker isn't reused.
            let _ = std::fs::remove_dir_all(directory);
            std::fs::create_dir_all(directory)
                .map_err(|e| format!("memtable: creating {}: {e}", directory.display()))?;

            let mut options = Options::default();
            options.create_if_missing(true);
            options.create_missing_column_families(true);

            // zstd as in the service. The small write buffer and block cache make flushes,
            // compactions and decompression of blocks frequent.
            let mut family = Options::default();
            family.set_compression_type(DBCompressionType::Zstd);
            family.set_write_buffer_size(8 << 20);
            let mut table = BlockBasedOptions::default();
            table.set_block_cache(&Cache::new_lru_cache(2 << 20));
            family.set_block_based_table_factory(&table);

            let db = DB::open_cf_descriptors(
                &options,
                directory,
                [
                    ColumnFamilyDescriptor::new("default", Options::default()),
                    ColumnFamilyDescriptor::new(COLUMN_FAMILY, family),
                ],
            )
            .map_err(|e| format!("memtable: opening the database: {e}"))?;

            Ok(Self {
                seed,
                directory: directory.to_path_buf(),
                db: Some(db),
            })
        }

        /// The keys and the values of the unit: receipt hashes with timestamps, and larger
        /// JSON-like values.
        fn entries(&self, unit: usize) -> Vec<([u8; 32], Vec<u8>)> {
            let mut rng = Rng::new(self.seed ^ (unit as u64 + 1).wrapping_mul(0x3e3_7ab1e));

            (0..KEYS)
                .map(|index| {
                    let mut key = [0; 32];
                    rng.fill(&mut key);
                    let value = if index % 2 == 0 {
                        (1_765_000_000_000_000_000u64 + (rng.next() >> 34)).to_string()
                    } else {
                        let len = rng.range(100, 400);
                        format!(
                            "{{\"transactions\":{{\"total\":{index}}},\"pad\":\"{}\"}}",
                            rng.string(b"0123456789abcdef", len)
                        )
                    };
                    (key, value.into_bytes())
                })
                .collect()
        }
    }

    impl Drop for Memtable {
        fn drop(&mut self) {
            drop(self.db.take());
            let _ = std::fs::remove_dir_all(&self.directory);
        }
    }

    fn failed(action: &str, error: &rocksdb::Error) -> String {
        format!("RocksDB failed to {action}: {error}")
    }

    fn check(index: usize, got: Option<&[u8]>, expected: &[u8]) -> Result<(), String> {
        match got {
            None => Err(format!("the stored key {index} isn't found")),
            Some(got) => {
                match difference(&format!("the value of the key {index}"), got, expected) {
                    Some(text) => Err(text),
                    None => Ok(()),
                }
            }
        }
    }

    impl Workload for Memtable {
        fn name(&self) -> &'static str {
            "memtable"
        }

        /// 0: reads from the memtable; 1: reads from flushed files; 2: a batched read and an
        /// iterator over flushed files; 3: reads after a compaction.
        fn units(&self) -> usize {
            UNITS
        }

        fn run(&mut self, unit: usize) -> Result<u64, String> {
            let db = self.db.as_ref().expect("the database is open");
            let family = db
                .cf_handle(COLUMN_FAMILY)
                .ok_or("RocksDB has lost the column family")?;
            let entries = self.entries(unit);
            let from_files = unit >= 1;

            for chunk in entries.chunks(BATCH) {
                let mut batch = WriteBatch::default();
                for (key, value) in chunk {
                    batch.put_cf(family, key, value);
                }
                db.write(batch).map_err(|e| failed("write a batch", &e))?;
            }
            if from_files {
                db.flush_cf(family).map_err(|e| failed("flush", &e))?;
            }
            if unit == 3 {
                db.compact_range_cf(family, None::<&[u8]>, None::<&[u8]>);
            }

            let mut read = Vec::with_capacity(KEYS * 220);
            if unit == 2 {
                let values =
                    db.batched_multi_get_cf(family, entries.iter().map(|(key, _)| key), false);
                for (index, (value, (_, expected))) in values.into_iter().zip(&entries).enumerate()
                {
                    let value = value.map_err(|e| failed("read a batch of keys", &e))?;
                    check(index, value.as_deref(), expected)?;
                    read.extend_from_slice(expected);
                }

                // The other units have removed their keys, so the iterator sees these only.
                let mut count = 0;
                let mut previous: Option<Box<[u8]>> = None;
                for item in db.iterator_cf(family, IteratorMode::Start) {
                    let (key, _) = item.map_err(|e| failed("iterate", &e))?;
                    if previous.as_ref().is_some_and(|previous| *previous >= key) {
                        return Err("the keys of the iterator are out of order".into());
                    }
                    previous = Some(key);
                    count += 1;
                }
                if count != KEYS {
                    return Err(format!(
                        "the iterator returned {count} keys instead of {KEYS}"
                    ));
                }
            } else {
                for step in 0..KEYS {
                    let index = (step * 7919) % KEYS;
                    let (key, expected) = &entries[index];
                    let value = db
                        .get_pinned_cf(family, key)
                        .map_err(|e| failed("read a key", &e))?;
                    check(index, value.as_deref(), expected)?;
                    read.extend_from_slice(expected);
                }
            }

            for chunk in entries.chunks(BATCH) {
                let mut batch = WriteBatch::default();
                for (key, _) in chunk {
                    batch.delete_cf(family, key);
                }
                db.write(batch).map_err(|e| failed("delete a batch", &e))?;
            }
            if from_files {
                db.flush_cf(family).map_err(|e| failed("flush", &e))?;
            }

            Ok(combine(&[unit as u64, digest(&read)]))
        }
    }
}

#[cfg(all(test, feature = "rocksdb"))]
mod tests {
    use super::build;

    #[test]
    fn units_are_repeatable_and_the_database_is_removed() {
        let directory =
            std::env::temp_dir().join(format!("corecheck-memtable-test-{}", std::process::id()));
        let mut workload = build(1, &directory).unwrap();
        let first: Vec<u64> = (0..workload.units())
            .map(|unit| workload.run(unit).unwrap())
            .collect();

        // In another order, over what the previous runs have left in the database.
        for unit in (0..workload.units()).rev() {
            assert_eq!(workload.run(unit).unwrap(), first[unit], "unit {unit}");
        }
        assert!(directory.join("CURRENT").exists());
        drop(workload);
        assert!(!directory.exists());

        // Another process, e.g. a reference CPU, gets the same digests.
        let mut again = build(1, &directory).unwrap();
        assert_eq!(again.run(2).unwrap(), first[2]);
        let mut other = build(2, &directory.with_extension("other")).unwrap();
        assert_ne!(other.run(2).unwrap(), first[2]);
    }
}
