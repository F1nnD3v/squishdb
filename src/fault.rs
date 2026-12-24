//! Storage fault hooks at each persistence boundary.
//!
//! Normal builds compile these to the plain file calls. Only unit tests
//! (`cfg(test)`) can install a handler, see `src/fault_tests.rs`.

use std::fs::File;
use std::io::{self, Write};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum Point {
    /// WAL frame bytes.
    WalAppend,
    /// WAL fsync with `sync_wal = true`.
    WalSync,
    /// Removal of a failed WAL frame.
    WalRollback,
    /// WAL reset after a checkpoint, or removal of a torn tail.
    WalTruncate,
    /// PAX page or index block bytes.
    PageWrite,
    CatalogWrite,
    CatalogSync,
    SuperblockWrite,
    SuperblockSync,
    /// Previous superblock bytes, written back after a failed publication.
    SuperblockRestore,
    /// Both superblocks of a new file or of the `VACUUM` temporary file.
    HeaderWrite,
    HeaderSync,
    /// Rename of the `VACUUM` temporary file over the database.
    VacuumReplace,
    VacuumReopen,
    /// Parent directory fsync after a rename or a file creation.
    DirSync,
    MvccLogWrite,
    MvccLogSync,
    /// Rename of a compacted MVCC log after `VACUUM`.
    MvccLogReplace,
}

#[cfg(not(test))]
#[inline(always)]
pub(crate) fn step<T>(_: Point, op: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    op()
}

#[cfg(not(test))]
#[inline(always)]
pub(crate) fn sync(_: Point, f: &File) -> io::Result<()> {
    f.sync_data()
}

#[cfg(not(test))]
#[inline(always)]
pub(crate) fn write_all(_: Point, f: &mut File, buf: &[u8]) -> io::Result<()> {
    f.write_all(buf)
}

#[cfg(test)]
pub(crate) use hooks::*;

#[cfg(test)]
mod hooks {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
    pub(crate) enum Phase {
        Before,
        /// Half of the buffer is in the file. Only writes have this phase.
        Half,
        After,
    }

    pub(crate) type Handler = Rc<dyn Fn(Point, Phase) -> io::Result<()>>;

    thread_local! {
        static HANDLER: RefCell<Option<Handler>> = const { RefCell::new(None) };
    }

    /// Runs `f` with `handler` installed on this thread, then restores the previous handler.
    pub(crate) fn with<T>(handler: Handler, f: impl FnOnce() -> T) -> T {
        struct Restore(Option<Handler>);
        impl Drop for Restore {
            fn drop(&mut self) {
                HANDLER.with(|h| *h.borrow_mut() = self.0.take());
            }
        }
        let _restore = Restore(HANDLER.with(|h| h.borrow_mut().replace(handler)));
        f()
    }

    fn handler() -> Option<Handler> {
        HANDLER.with(|h| h.borrow().clone())
    }

    pub(crate) fn step<T>(p: Point, op: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        let Some(h) = handler() else { return op() };
        h(p, Phase::Before)?;
        let out = op()?;
        h(p, Phase::After)?;
        Ok(out)
    }

    /// Skips the real fsync while a handler is installed. Process-level tests cannot observe it.
    pub(crate) fn sync(p: Point, f: &File) -> io::Result<()> {
        if handler().is_some() {
            step(p, || Ok(()))
        } else {
            f.sync_data()
        }
    }

    pub(crate) fn write_all(p: Point, f: &mut File, buf: &[u8]) -> io::Result<()> {
        let Some(h) = handler() else { return f.write_all(buf) };
        h(p, Phase::Before)?;
        let (a, b) = buf.split_at(buf.len() / 2);
        f.write_all(a)?;
        h(p, Phase::Half)?;
        f.write_all(b)?;
        h(p, Phase::After)
    }
}
