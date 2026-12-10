//! Convert a host image to a separate output file; never open a device.
//! Usage: cargo run --example migrate_image --features migrate -- INPUT OUTPUT BLOCK_SIZE [--stats]
use littlefs::{
    Filesystem,
    ram::{RamStorage, Stats},
};
use std::{
    env, fs,
    io::{self, Write},
};
fn convert<const B: u32>(image: &mut [u8]) -> io::Result<Stats> {
    if !image.len().is_multiple_of(B as usize) || image.len() / B as usize > u32::MAX as usize {
        return Err(io::Error::other(
            "image length does not match block geometry",
        ));
    }
    let mut media = RamStorage::<B, 16, 16, 32, 8>::from_image(image);
    Filesystem::<_>::migrate(&mut media)
        .map_err(|e| io::Error::other(format!("migration: {e:?}")))?;
    Ok(media.stats)
}
fn main() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let (input, output, block, report) = match args.as_slice() {
        [i, o, b] => (i, o, b, false),
        [i, o, b, flag] if flag == "--stats" => (i, o, b, true),
        _ => {
            return Err(io::Error::other(
                "expected INPUT OUTPUT BLOCK_SIZE [--stats]",
            ));
        }
    };
    if !fs::metadata(input)?.is_file() {
        return Err(io::Error::other("input must be a regular image file"));
    }
    let mut image = fs::read(input)?;
    let stats = match block.to_str() {
        Some("128") => convert::<128>(&mut image)?,
        Some("256") => convert::<256>(&mut image)?,
        Some("512") => convert::<512>(&mut image)?,
        Some("1024") => convert::<1024>(&mut image)?,
        Some("4096") => convert::<4096>(&mut image)?,
        _ => return Err(io::Error::other("unsupported block size")),
    };
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output)?
        .write_all(&image)?;
    if report {
        println!(
            concat!(
                "{{\"read_calls\":{},\"read_bytes\":{},\"prog_calls\":{},",
                "\"prog_bytes\":{},\"erase_calls\":{},\"sync_calls\":{}}}"
            ),
            stats.reads, stats.read_bytes, stats.progs, stats.prog_bytes, stats.erases, stats.syncs
        );
    }
    Ok(())
}
