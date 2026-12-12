//! GPS density map: lazy-initialized on first switch to Map mode.
//! Nothing in this module runs at photo-viewer startup.

pub mod cache;
pub mod scanner;
pub mod spatial;
