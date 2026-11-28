//! Kernel health (#659 phase 2): the RWDT feed from the healthy path, the crash record, the bounded reset and
//! `bootstate::confirm_good`. An empty seam until that slice fills it; its `mod` line in main.rs is in both esp32p4
//! profiles, so the slice gates what it needs from inside this file and never edits main.rs.
