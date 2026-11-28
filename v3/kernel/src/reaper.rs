//! The reaper (#659 phase 2): gives an ended process's memory, view and owner id back. An empty seam until the
//! lifecycle slice fills it; its `mod` line in main.rs is in both esp32p4 profiles, so the slice gates what it needs
//! from inside this file and never edits main.rs.
