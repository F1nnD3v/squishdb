# File format and compatibility

This page has the compatibility policy, the reader and writer matrix, and the byte layout of `.sqdb` files. The current format is version 5 (`SQSHDB05`).

Rules marked **Proposal** need a decision from the project owner before 1.0. The other rules describe what the code does and what the tests check.

## Three separate versions

| Version | Where | Changes when |
|---|---|---|
| Crate version | `Cargo.toml`, `squishdb --version` | Every release |
| File format version | Superblock bytes 0 to 12 | The bytes on disk change in a way that an older release cannot read |
| Binding ABI | `include/squishdb.h` | A C function, struct, or constant changes |

One file format can span many crate versions. Every published release so far (`v0.5.0-alpha.1` to `v0.6.0-alpha.2`) writes format 5.

**Proposal.** From 1.0, a patch release never changes the file format or the C ABI. A minor release may add a format version or C functions. Removing or changing a C function needs a major release.

## Reader and writer matrix

| Release | Format 4 | Format 5 | Format 6 or later |
|---|---|---|---|
| `v0.4.0-alpha.1` (no published binary) | Read, write | Refuses | Refuses |
| `v0.5.0-alpha.1` to `alpha.3` | Do not use, see below | Read, write | Refuses |
| `v0.6.0-alpha.1` and `alpha.2` | Read, upgrade | Read, write | Refuses |
| Current source | Read, upgrade | Read, write | Refuses |

"Refuses" means that the open returns an error and leaves the main file and the WAL unchanged. The only write is the empty lock sidecar.

`python3 scripts/format_compat.py check --bin target/release/squishdb` tests the format 5 and format 6 columns with the published binaries. CI runs it on Linux. `tests/format_compat.rs` tests the last row on Linux, Windows, and macOS.

**Do not open format 4 files with `v0.5.0-alpha.1` to `alpha.3`.** They drop commits that are still in a format 4 WAL. Their first checkpoint also overwrites the old catalog before the new one is active, so a crash at that point makes the file unreadable. The current source fixes both.

## Policy

### Unknown versions and tags

- A file whose newest superblock has a later version is refused with `on-disk format v6 is newer than supported format v5; upgrade SquishDB`. An older superblock in the other slot is not used.
- An unknown tag in the superblock, the catalog, or a valid WAL frame makes the open fail.
- An unknown codec in a page or index block fails the query that reads it. Other tables stay readable.

**Proposal.** Every new codec ID, column type, index kind, WAL operation, or catalog field needs a new file format version, even if old files stay valid. The published releases make this necessary. `v0.5.0-alpha.2` and `alpha.3` open the previous generation without an error if the newest catalog has an unknown tag. All three do so if the superblock names an unknown compression algorithm. They do refuse a higher version number.

**Proposal.** These superblock fields never move, so that every release can recognize a later format: the prefix `SQSHDB` at 0, the version at 8, the generation at 12, the CRC32 at 508, and the two slots at 0 and 512.

### Upgrades

- A read-only open never changes the main file or the WAL. It reads format 4 as it is.
- A writable open does not change the main file. The first checkpoint upgrades it. `upgrade_format()`, `CHECKPOINT`, `VACUUM`, `BACKUP TO`, and closing a writable `Database` all run one, even if you wrote nothing.
- `SharedDatabase` upgrades at its first checkpoint, not on close.
- The upgrade appends the new catalog, syncs it, writes the inactive superblock, and syncs that. It then replaces the old superblock, so that no reader finds the old generation. The WAL is truncated last.
- A crash before the new superblock is complete leaves the old generation and its WAL in use. A crash after that leaves the new generation, which already contains the WAL's commits.

**Proposal.** Keep this automatic upgrade for 1.x. The alternative is to refuse writes until the user calls `upgrade_format()`. That protects users who want to go back, but every application would need an upgrade step.

**Proposal.** Every 1.x release reads and upgrades format 4 and later. Format 4 has no published binary, so the owner may prefer to drop it.

**Proposal.** A later format must commit its new superblock before it writes a new kind of WAL record or a new frame layout. The WAL has no version of its own, and older readers treat an unknown frame layout as a torn tail. The current source does not do this for format 4. It appends format 5 records to the WAL of a format 4 file until the first checkpoint.

### Rollback

An upgrade cannot be reversed. Before opening a database for writing with a new release, keep a backup that the old reader supports.

For format 4 (`SQSHDB04`), do not open the file with `v0.5.0-alpha.1` to `alpha.3`, even to run `BACKUP TO`. These releases can lose format 4 WAL commits. Follow these steps instead:

1. Stop all processes using the database and close every handle. Do not reopen it with an affected release.
2. Copy `mydb.sqdb` and its matching `mydb.sqdb-wal`, if present, to a safe location. Keep both files together and leave them untouched.
3. Make a separate copy of the saved files under a new database path. Open that copy with `v0.6.0-alpha.1` (or a later release that supports format 4) and check that all expected data, including WAL commits, is present after the upgrade.

For a database that the old release reads and writes safely, you can also run `BACKUP TO 'before.sqdb';` with that release before upgrading.

To go back, close all handles and restore the pre-upgrade backup to a separate path. Restore its matching WAL, if one was copied, and use a reader that supports the backup format. Do not reuse the WAL of the upgraded database or delete the only copy of a WAL. Keep the upgraded files until you have verified the restored database.

Commits made after the upgrade are not in the backup. Move them with `squishdb export` and `squishdb import` if the old release supports the exported data.

No format rollback is needed between releases that can both read and write the same file format.

### Damaged files

- If the newest superblock is damaged, the open uses the other one. If the WAL has commits for the damaged generation, the open fails with `WAL frame generation N exceeds database generation M`.
- If the newest catalog fails its CRC32, the open uses the older generation without a warning. A crash cannot cause this, because the catalog is synced before its superblock. Media damage can.

**Proposal.** Make a damaged newest catalog an open error before 1.0, with an explicit recovery option. The current behavior can hide the last checkpoint.

## Byte layout

Fixed-width integers are little-endian on every platform. `uvarint` is LEB128 with up to 64 bits. `zigzag` is a zigzag-encoded signed integer stored as a `uvarint`. A `str` is a `uvarint` byte length followed by UTF-8. Every CRC32 is the IEEE polynomial used by zlib.

A file has two 512-byte superblocks at offsets 0 and 512. Pages, index blocks, and catalogs follow from offset 1024 in the order they were written. A checkpoint only appends. `VACUUM` writes a new file and renames it over the old one.

### Superblock

| Offset | Size | Field |
|---:|---:|---|
| 0 | 8 | Magic, `SQSHDB05` (`SQSHDB04` in format 4) |
| 8 | 4 | Format version |
| 12 | 8 | Generation, plus 1 at each checkpoint |
| 20 | 8 | Catalog offset |
| 28 | 4 | Catalog stored length |
| 32 | 4 | Catalog uncompressed length |
| 36 | 1 | Catalog compression algorithm |
| 37 | 3 | Zero |
| 40 | 4 | CRC32 of the stored catalog |
| 44 | 4 | Next table ID |
| 48 | 8 | Next page ID |
| 56 | 8 | Offset where the next write starts |
| 64 | 444 | Zero |
| 508 | 4 | CRC32 of bytes 0 to 507 |

The valid slot with the higher generation is active, and a checkpoint writes the other one. In format 4 the field at 56 is the start of the catalog, not its end. A writer must start after the catalog.

### Catalog

Format 5 starts with the `uvarint` 5. Format 4 has no version prefix.

1. A `uvarint` table count, then each table: ID (`uvarint`), name (`str`), next rowid (`zigzag`), cluster columns, columns, `CHECK` constraints (format 5), foreign keys (format 5), and page entries. Each list starts with a `uvarint` count.
2. A `uvarint` index count, then each index.

| Entry | Fields in order |
|---|---|
| Column | Name, type (1 byte), flags (1 byte), default value if flag 8 is set. Flags are 1 primary key, 2 not null, 4 unique, 8 has default |
| `CHECK` | Has-name byte, name if set, expression SQL |
| Foreign key | Has-name byte, name if set, columns, parent table, parent columns, delete action, update action |
| Page | Page ID, offset, stored length, raw length, compression, CRC32, row count, minimum and maximum rowid (`zigzag`), zone maps, Bloom filters, deleted slots as deltas |
| Zone map | Null count, has-bounds byte, minimum and maximum value if set |
| Bloom filter | Present byte, then hash count (1 byte), byte length, and bits if present |
| Index, format 5 | Name, table, kind, unique byte, columns with a descending byte each, hash blocks, B-tree blocks |
| Index, format 4 | Name, table, column, hash blocks |
| Hash block | Minimum and maximum hash (8 bytes each), offset, stored length, raw length, compression, CRC32, entry count |
| B-tree block | Minimum key, maximum key, offset, stored length, raw length, compression, CRC32, entry count. A key is a count followed by values |

A CRC32 takes 4 bytes. Counts, IDs, offsets, and lengths are `uvarint`.

### Pages

A page is a 4-byte header length, a 4-byte header CRC32, the header, and the chunks. The header has the row count, the stored column count, the rowid chunk entry, and one entry per column. A chunk entry is a compression byte, raw length, stored length, and a 4-byte CRC32 of the stored bytes. Chunks follow in the same order without gaps.

An `INTEGER PRIMARY KEY` column has an empty chunk, because it equals the rowid. Columns added after the page was written have no entry and read as their default.

A column chunk is a validity byte, a bitmap if the byte is 2, and a codec stream of the non-null values. Bitmaps and packed integers put the lowest bit first.

### Tags

| Tag | Values |
|---|---|
| Compression | 0 none, 1 Deflate, 2 Brotli |
| Column type | 1 `INTEGER`, 2 `REAL`, 3 `TEXT`, 4 `BLOB` |
| Value | 0 null, 1 integer (`zigzag`), 2 real (8 bytes, IEEE-754 bits), 3 text, 4 blob |
| Validity | 0 all valid, 1 all null, 2 bitmap |
| Integer codec | 0 constant, 1 frame of reference, 2 packed deltas, 3 varint deltas, 4 run length, 5 dictionary, 6 raw |
| Real codec | 0 constant, 1 scaled decimal, 2 byte shuffle, 3 raw |
| Text and blob codec | 0 constant, 1 front-coded dictionary, 2 lengths then bytes |
| Index kind | 1 hash, 2 B-tree |
| B-tree key | Value tags, plus 10 integer delta and 11 shared text prefix |
| Foreign key action | 0 no action, 1 restrict, 2 cascade, 3 set null, 4 set default |
| WAL operation | 1 create table, 2 drop table, 3 insert, 4 delete, 5 update, 6 create index, 7 drop index, 8 set cluster columns, 9 add column. Format 5 adds 10 create table with constraints, 11 create index with options, 12 add column with constraints, 13 drop column, 14 rename column |

### Index blocks

A hash block is an entry count, then the hash delta, page ID, and slot of each entry, sorted by hash. The hash function in `src/index.rs` is part of the format, because stored hashes and Bloom filters depend on it.

A B-tree block is an entry count, a key column count, then the key values, page ID, and slot of each entry in index order. Both kinds are compressed as a whole. Their CRC32 is in the catalog.

### WAL

`mydb.sqdb-wal` is a sequence of frames, one per commit.

| Offset | Size | Field |
|---:|---:|---|
| 0 | 4 | `SQWL` |
| 4 | 8 | Generation of the superblock that the commit builds on |
| 12 | 4 | Payload length |
| 16 | 4 | CRC32 of bytes 0 to 15 and the payload |
| 20 | n | Operation count, then the operations |

`v0.4.0-alpha.1` computed the CRC32 over the payload only. Readers accept that form only while the main file is format 4.

Replay applies frames whose generation equals the active superblock's. It skips older frames, because a checkpoint already contains them. A frame with a later generation is an error. Replay stops at the first incomplete frame or CRC32 mismatch, and a writable open cuts the file there.

### Sidecar files

| File | Lifetime |
|---|---|
| `-wal` | Created by a writable open, emptied by a checkpoint. A clean `Database` close removes it if it is empty. It holds committed data until then, so never delete it separately |
| `.lock`, `-mvcc.commit.lock`, `-mvcc.snap.lock` | Empty files for OS locks. They stay after close. Delete them only when no process has the database open |
| `-mvcc.log` | Written by `SharedDatabase` to detect write conflicts, and shortened by its `VACUUM`. It holds no row data. Delete it only when no process has the database open |
| `.vacuum`, `.backup_tmp` | Temporary files. One left by a crash is safe to delete |

A record in `-mvcc.log` is `SQMV`, an 8-byte commit version, a flag byte (1 for `VACUUM`), a 4-byte payload length, a 4-byte CRC32 of the payload, and the payload.

Sidecar files have the format version of their main file. Move or copy `-wal` together with it.

## Fixtures

`tests/fixtures/format` has files written by each release. `MANIFEST.json` records the writer, its SHA-256, and the SHA-256 of each file. The expected rows come from a model in `scripts/format_compat.py`, not from SquishDB. Never replace a committed fixture. After a release, add its archive SHA-256 to `RELEASES` in the script, run `python3 scripts/format_compat.py generate`, and add the new names to `FIXTURES` in `tests/format_compat.rs`.

Each history has explicit commits, rollbacks, updates, deletes, `ALTER TABLE`, and indexes. Format 5 files add foreign keys, `CHECK`, a savepoint, and a descending composite index. The `-wal` fixtures come from a process that was killed before its checkpoint. No published binary writes format 4, so the script builds that writer from the first public commit.

Before a release, follow the [release checklist](RELEASE_CHECKLIST.md).
