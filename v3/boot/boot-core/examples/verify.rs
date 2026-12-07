//! Verify an ESP image file with the core parser: `verify <image.bin> [p4|c6|c6-kernel]` (default p4). check.sh runs it
//! on real `esptool elf2image` outputs (the P4 stage; the C6 stage and kernel, #735), so the parser is pinned against
//! the real packer and not only against the test builder. `c6-kernel` also checks that the C6 stage can load it (every
//! segment inside boot_core::c6::KERNEL_MAP, the entry inside a segment).
//! Exit 0 and one `OK ...` line, or exit 1.
use boot_core::flash::{FlashError, FlashRead};
use std::process::ExitCode;

struct File(Vec<u8>);
impl FlashRead for File {
    fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), FlashError> {
        let o = offset as usize;
        buf.copy_from_slice(self.0.get(o..o + buf.len()).ok_or(FlashError)?);
        Ok(())
    }
}

fn main() -> ExitCode {
    let Some(path) = std::env::args().nth(1) else {
        eprintln!("usage: verify <image.bin> [p4|c6|c6-kernel]");
        return ExitCode::from(2);
    };
    let kind = std::env::args().nth(2).unwrap_or_else(|| "p4".into());
    let chip_id = match kind.as_str() {
        "p4" => boot_core::image::CHIP_ID_ESP32P4,
        "c6" | "c6-kernel" => boot_core::c6::CHIP_ID,
        k => {
            eprintln!("unknown image kind {k}");
            return ExitCode::from(2);
        }
    };
    let data = std::fs::read(&path).expect("read image");
    let len = data.len() as u32;
    match boot_core::image::verify(
        &mut File(data),
        0,
        len,
        boot_core::image::VerifyOpts { chip_id, require_hash: true },
        &mut || {},
    ) {
        Ok(v) => {
            if kind == "c6-kernel" {
                if let Err(e) = boot_core::image::check_loadable(&v, &boot_core::c6::KERNEL_MAP) {
                    println!("FAIL the C6 stage cannot load it: {e:?}");
                    return ExitCode::FAILURE;
                }
            }
            let hex: String = v.sha256.iter().map(|b| format!("{b:02x}")).collect();
            println!(
                "OK len {} of {} segs {} entry 0x{:08x} sha256 {}",
                v.image_len, len, v.segment_count, v.entry, hex
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            println!("FAIL {e:?}");
            ExitCode::FAILURE
        }
    }
}
