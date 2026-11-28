//! Write the v3 partition table (boot_core::layout, IDF binary format with MD5): `layout_table <out.bin>`. check.sh
//! feeds the output to IDF's gen_esp32part.py, so the format is pinned against the real tool, not only our parser.
fn main() {
    let Some(path) = std::env::args().nth(1) else {
        eprintln!("usage: layout_table <out.bin>");
        std::process::exit(2);
    };
    std::fs::write(&path, boot_core::layout::table_bytes()).expect("write table");
}
