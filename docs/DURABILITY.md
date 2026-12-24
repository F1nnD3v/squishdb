# Durability and recovery

This page defines what a commit result means after a storage error or a crash, and lists the tests behind each claim.

## What a commit result means

A transaction reaches disk as one WAL frame with a CRC32. Recovery replays the whole frame or none of it.

| Result | `sync_wal = false` | `sync_wal = true` |
|---|---|---|
| `Ok` | The frame is in the OS page cache. It survives a process crash. A power loss can remove it. | The frame was fsynced. It survives a process crash, and a power loss if the disk honors fsync. |
| `Err`, and `is_commit_outcome_unknown()` is false | The transaction did not commit. SquishDB cut its bytes from the WAL. | Same. SquishDB also fsynced the cut. |
| `Err`, and `is_commit_outcome_unknown()` is true | The write failed and so did the cut. Recovery may find the whole transaction or nothing. | Same, for a failed write or fsync. |
| No result, the process died | The whole transaction or nothing. | Same. |

Read the data back before you retry a transaction with an unknown outcome. `Error::is_commit_outcome_unknown` is a Rust method. The C ABI, JSON-RPC, and the bindings return their I/O error code with a message that contains `commit outcome unknown`.

A `Database` handle hides a transaction with an unknown outcome and cuts it from the WAL before the next commit. `SharedDatabase` cannot do that, because another process may have committed after it. It reads the WAL again and accepts the transaction if the frame is complete.

`bulk_insert` does not write to the WAL. Its rows are durable after the next successful `checkpoint`.

## Checkpoint, VACUUM, and the MVCC log

- The superblock write publishes a checkpoint. If that write or its fsync fails, SquishDB restores the previous superblock and keeps the WAL.
- An automatic checkpoint runs after its commit is in the WAL. A failed one does not fail the commit. The next commit above the row threshold tries again, and an explicit `checkpoint` call returns the error.
- The rename publishes a `VACUUM`. An earlier failure removes the temporary file and leaves the database file as it was.
- `squishdb optimize --apply` publishes through the same rename. Before it, the command reads the new file back and compares every row of the rewritten tables with the original. `src/optimize_tests.rs` fails and interrupts the rewrite at its storage boundaries. It samples every fifteenth page write and covers all other boundaries.
- Two failures leave a `Database` handle out of step with its file. One is a superblock that SquishDB could not restore. The other is a `VACUUM` rename followed by a failed reopen or directory fsync. The handle then refuses writes until you reopen the database. `SharedDatabase` reloads by itself.
- `SharedDatabase` writes the MVCC log record before the WAL frame. A process that dies between the two leaves a record without a commit, so another writer can get `Error::Busy` for a conflict with a transaction that never happened. A retry succeeds.

## Test matrix

| Failure | Boundaries | Method | `sync_wal` | Writers |
|---|---|---|---|---|
| Disk full before a write, after half of it, or after all of it | WAL append, pages, catalog, superblock, `VACUUM` header, MVCC log | Injected error | off, on | One `Database`, two `SharedDatabase` handles |
| Failed fsync, rename, truncate, reopen, or directory fsync | All of them | Injected error before or after the call | off, on | Same |
| The same failures, and every later call in that operation fails too | All of them | Injected error | off, on | Same |
| Process termination | Before, inside, and after every boundary | Copy of the files at that moment | on | Same |
| Process termination | MVCC log, WAL append, WAL fsync, checkpoint | `abort()` in a child process while the parent holds a rival transaction | on | Two processes |
| Process termination | Random times | `SIGKILL` or `TerminateProcess` in [tests/crash_kill.rs](../tests/crash_kill.rs) | off, on | One process, two processes |
| Full filesystem | Whichever write runs out of space | Loop-mounted ext4 image | on | One process |
| Failing block device, then remount | Random times | `dm-flakey` with `error_writes` | on | One process |

CI runs every row except the last two on Linux, Windows, and macOS. The last two need root on a disposable Linux machine. The `enospc` mode has passed on Linux 6.18 with ext4. No `flakey` result is recorded yet.

The first six rows cover error handling and process termination. A killed process keeps its completed writes in the page cache, so these rows say nothing about power loss. Only `flakey` drops cached writes.

After each injected failure or termination, the tests open a copy of the files four times and write to it after the first check. They compare rows with an oracle kept outside the database, compare an indexed lookup with a scan, try rows that violate each constraint, and check that the superblock generation and MVCC version never decrease.

`BACKUP TO` is not in the matrix. Issues #20 and #21 cover its snapshot and publication errors.

## Known limits

- Linux can mark pages clean after a failed fsync, and a later fsync then succeeds without writing them. A checkpoint retry writes its own pages again. It does not rewrite pages that an earlier `bulk_insert` wrote.
- If the directory fsync after a `VACUUM` rename fails and another `SharedDatabase` process commits, a power loss that undoes the rename leaves WAL frames newer than the database file. Opening it then returns `Error::Corruption`.

## Run the tests

```bash
cargo test --lib fault_tests

# Replay one boundary from a failure message, or try another seed
SQUISHDB_FAULT_SEED=1 SQUISHDB_FAULT_BOUNDARY=17 cargo test --lib fault_tests

# Disposable Linux machine, as root
scripts/storage_faults_linux.sh enospc
scripts/storage_faults_linux.sh flakey
```
