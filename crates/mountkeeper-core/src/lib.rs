//! mountkeeper core: mount discovery, scanning, cache, and safe actions.
//! No terminal code lives here.

pub mod actions;
pub mod error;
pub mod mounts;
pub mod safety;
pub mod scan;
pub mod store;

pub use error::{Error, Result};
pub use mounts::{Mount, MountId, MountInfo, MountProvider};
pub use safety::{Session, WritePermit};
pub use scan::{DirLister, Entry, EntryKind, ScanEvent, ScanReport, ScanStatus};
pub use store::Store;
