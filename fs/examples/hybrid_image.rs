//! Host tool: writes a hybrid card image (MBR, a LittleFS system partition, a FAT bulk partition, a few files) to a file.
//! For a bench row that must not touch a real card's layout: the image is mounted from RAM or from a spare region by a
//! bench-only image, never written to the owner's card by this tool (#840).
//!
//!     cargo run -p lichen-fs --release --example hybrid_image -- OUT.img [TOTAL_MIB [SYS_MIB]]   (default 64 and 16)

use lichen_fs::{
    format_hybrid, BlockDevice, BlockError, FsService, HybridBackend, HybridToken, OpenMode, Rights, SECTOR,
};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;

#[derive(Clone)]
struct FileDisk(std::rc::Rc<File>, u64);

impl BlockDevice for FileDisk {
    fn sector_count(&self) -> u64 {
        self.1
    }
    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        self.0.read_exact_at(buf, lba * SECTOR as u64).map_err(|_| BlockError::Io)
    }
    fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        self.0.write_all_at(buf, lba * SECTOR as u64).map_err(|_| BlockError::Io)
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let out = args.next().expect("usage: hybrid_image OUT.img [TOTAL_MIB [SYS_MIB]]");
    let total_mib: u64 = args.next().map_or(64, |a| a.parse().expect("TOTAL_MIB"));
    let sys_mib: u64 = args.next().map_or(16, |a| a.parse().expect("SYS_MIB"));
    let file =
        OpenOptions::new().read(true).write(true).create_new(true).open(&out).expect("create (it must not exist)");
    file.set_len(total_mib << 20).unwrap();
    let dev = FileDisk(std::rc::Rc::new(file), (total_mib << 20) / SECTOR as u64);
    format_hybrid(dev.clone(), (sys_mib << 20) / SECTOR as u64).expect("format");
    let mut token = HybridToken::<FileDisk, 4>::new();
    let mut fs = FsService::<HybridBackend<FileDisk, 4>, 4>::mount(dev, &mut token).expect("mount");
    let root = fs.grant("/", Rights::READ_WRITE).unwrap();
    for (path, data) in [("/sys/hello.txt", "system volume (LittleFS)\n"), ("/sd/hello.txt", "bulk volume (FAT)\n")] {
        if path.starts_with("/sd") {
            fs.mkdir(&root, "/sd").unwrap();
        }
        let h = fs.open(&root, path, OpenMode::Create).unwrap();
        fs.write(&root, h, data.as_bytes()).unwrap();
        fs.close(&root, h).unwrap();
    }
    fs.unmount().unwrap();
    println!("{out}: {total_mib} MiB, system partition {sys_mib} MiB");
}
