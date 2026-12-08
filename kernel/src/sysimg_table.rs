//! The kernel's `SYSTEM_IMAGES` (#782, ADR-001 section 3): the binary table `tools/sysbundle.py` generated, embedded as
//! built (kernel/build.rs). `kcore::sysimg::SysTable::parse` reads it. A prod build embeds the empty table: a header with
//! no entries, so no bundle image is ever started. `#[used]` keeps the bytes in every image until the boot path reads them.
#[used]
pub static SYSTEM_IMAGES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/sysimg-table.bin"));
