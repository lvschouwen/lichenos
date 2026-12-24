//! #756: the table from the linker's relocations, on a small app made here. The real ones are in `sdk/check.sh`, where
//! every example is linked a second time.
use crate::app::{admit, app, image_at};
use lichen_abi::manifest::{Manifest, MAX_LEN};
use lichen_abi::{ABI_VERSION, IMAGE_MAGIC};

const TEXT: u32 = 0x4840_0000;
const DATA: u32 = 0x4870_0000;
const STACK: u32 = 1024;
/// Where `.text` and `.data` start in the image.
const CODE: u32 = 24;
const INIT: u32 = 40;
const LEN: u32 = 48;

/// Symbol numbers of the test's symbol table.
const IN_TEXT: u32 = 1;
const IN_DATA: u32 = 2;
const END: u32 = 3;
const CONSTANT: u32 = 4;
const WEAK: u32 = 5;

const RVC_JUMP: u32 = 45;
const HI20: u32 = 26;
const WORD: u32 = 1;

struct Rel {
    at: u32,
    ty: u32,
    sym: u32,
    add: u32,
}

fn rel(at: u32, ty: u32, sym: u32, add: u32) -> Rel {
    Rel { at, ty, sym, add }
}

/// The relocations of `.text` and `.data` in `good`'s image.
fn good() -> (Vec<Rel>, Vec<Rel>) {
    (
        vec![rel(TEXT + CODE, HI20, IN_DATA, 0x900), rel(TEXT + 28, RVC_JUMP, IN_TEXT, 0)],
        vec![rel(DATA + STACK, WORD, IN_TEXT, 4)],
    )
}

/// An ELF as `cargo build` leaves it: header and code, 8 bytes of `.data`, `.stack`, symbols, relocations, a manifest.
fn build(text: &[Rel], data: &[Rel]) -> Vec<u8> {
    let mut img: Vec<u8> = [IMAGE_MAGIC, ABI_VERSION, TEXT + CODE, DATA + STACK + 16, TEXT + LEN, 0x1_0000]
        .iter()
        .flat_map(|w| w.to_le_bytes())
        .collect();
    // lui a0, %hi(data + 0x900): rounded up, because the low part is negative
    for w in [(DATA + STACK + 0x900 + 0x800) & 0xFFFF_F000 | 0x537, 0, 0, 0, TEXT + CODE + 4, 7] {
        img.extend_from_slice(&u32::to_le_bytes(w));
    }
    let m = Manifest {
        abi: ABI_VERSION,
        caps: 0,
        services: 0,
        heap_max: 4096,
        shm_max: 0,
        handles: 4,
        cpu_permille: 50,
        name: "small",
        version: "1",
    };
    let mut blob = [0u8; MAX_LEN];
    let n = m.encode(&mut blob).unwrap();
    let sym = |value: u32, shndx: u16| {
        let mut s = [0u8; 16];
        s[4..8].copy_from_slice(&value.to_le_bytes());
        s[14..16].copy_from_slice(&shndx.to_le_bytes());
        s
    };
    let symbols =
        [sym(0, 0), sym(TEXT + CODE, 1), sym(DATA + STACK, 2), sym(TEXT + LEN, 0xFFF1), sym(0x1000, 0xFFF1), sym(0, 0)]
            .concat();
    let rela = |r: &[Rel]| -> Vec<u8> {
        r.iter().flat_map(|r| [r.at, r.sym << 8 | r.ty, r.add]).flat_map(|w| w.to_le_bytes()).collect()
    };
    let mut f = vec![0u8; 52];
    f[..7].copy_from_slice(b"\x7fELF\x01\x01\x01");
    for (at, v) in [(16, 2u16), (18, 243), (40, 52), (42, 32), (44, 3), (46, 40), (48, 9), (50, 8)] {
        f[at..at + 2].copy_from_slice(&v.to_le_bytes());
    }
    let img_at = 52 + 3 * 32;
    for p in [
        [1, img_at, TEXT, TEXT, INIT, INIT, 5, 4],
        [1, img_at, DATA, DATA, 0, STACK, 6, 4],
        [1, img_at + INIT, DATA + STACK, TEXT + INIT, 8, 8, 6, 4],
    ] {
        f.extend(p.iter().flat_map(|w: &u32| w.to_le_bytes()));
    }
    f.extend_from_slice(&img);
    let names = b"\0.text\0.data\0.stack\0.symtab\0.rela.text\0.rela.data\0.lichen.manifest\0.shstrtab\0";
    let name = |n: &str| names.windows(n.len()).position(|w| w == n.as_bytes()).unwrap() as u32;
    let mut table = vec![[0u32; 10]];
    table.push([name(".text"), 1, 6, TEXT + CODE, img_at + CODE, INIT - CODE, 0, 0, 4, 0]);
    table.push([name(".data"), 1, 3, DATA + STACK, img_at + INIT, 8, 0, 0, 4, 0]);
    table.push([name(".stack"), 8, 3, DATA, 0, STACK, 0, 0, 16, 0]);
    for (n, ty, link, info, bytes) in [
        (".symtab", 2, 0, 0, &symbols),
        (".rela.text", 4, 4, 1, &rela(text)),
        (".rela.data", 4, 4, 2, &rela(data)),
        (".lichen.manifest", 1, 0, 0, &blob[..n].to_vec()),
        (".shstrtab", 3, 0, 0, &names.to_vec()),
    ] {
        table.push([name(n), ty, 0, 0, f.len() as u32, bytes.len() as u32, link, info, 4, 0]);
        f.extend_from_slice(bytes);
    }
    for (at, v) in [(20, 1), (24, TEXT + CODE), (28, 52), (32, f.len() as u32), (36, 1)] {
        f[at..at + 4].copy_from_slice(&u32::to_le_bytes(v));
    }
    f.extend(table.iter().flatten().flat_map(|w| w.to_le_bytes()));
    f
}

fn refused(text: Vec<Rel>, data: Vec<Rel>) -> String {
    app(&build(&text, &data)).unwrap_err()
}

#[test]
fn a_build_becomes_an_app_that_moves() {
    let (t, d) = good();
    let a = app(&build(&t, &d)).unwrap();
    // two words: 8 bytes of head, one byte each
    assert_eq!(a.moves, Some((2, 10)));
    let word = |img: &[u8], at: u32| u32::from_le_bytes(img[at as usize..at as usize + 4].try_into().unwrap());
    let there = image_at(&a.elf, 11).unwrap();
    let d = 3 * 0x2_0000;
    for at in (0..LEN).step_by(4) {
        let moved = [8, 12, 16, CODE, INIT].contains(&at);
        assert_eq!(word(&there, at), word(&a.bin, at) + if moved { d } else { 0 }, "{at}");
    }
    // the relocations and symbols stayed behind
    assert!(a.elf.len() < build(&t, &[]).len());
    assert_eq!(admit(&a.elf).unwrap().0, 8);
}

#[test]
fn a_build_without_relocations_keeps_its_place_and_says_so() {
    let b = build(&[], &[]);
    // no relocation sections at all: rename their type away
    let shoff = u32::from_le_bytes(b[32..36].try_into().unwrap()) as usize;
    let mut plain = b.clone();
    for i in [5, 6] {
        plain[shoff + 40 * i + 4] = 1;
    }
    let a = app(&plain).unwrap();
    assert_eq!(a.moves, None);
    assert!(admit(&a.elf).unwrap().2.is_none());
    assert!(image_at(&a.elf, 9).unwrap_err().contains("--emit-relocs"));
}

#[test]
fn what_would_break_at_another_place_is_refused_by_name() {
    let one = |r: Rel| refused(vec![r], vec![]);
    assert!(one(rel(TEXT + CODE, 20, IN_DATA, 0)).contains("R_RISCV_GOT_HI20"));
    assert!(one(rel(TEXT + CODE, 46, IN_DATA, 0)).contains("R_RISCV_RVC_LUI"));
    assert!(one(rel(TEXT + CODE, 200, IN_DATA, 0)).contains("relocation type 200"));
    // code that reaches a fixed address by its distance
    for sym in [CONSTANT, WEAK] {
        assert!(one(rel(TEXT + 28, 23, sym, 0)).contains("not in the app"));
    }
    // half of a difference; both halves cancel
    assert!(one(rel(TEXT + 28, 35, IN_TEXT, 0)).contains("half of an address difference"));
    let both = vec![rel(TEXT + 28, 35, IN_TEXT, 0), rel(TEXT + 28, 39, IN_DATA, 0)];
    assert_eq!(app(&build(&both, &[])).unwrap().moves, Some((0, 8)));
    // the image does not hold the address the relocation speaks of
    assert!(one(rel(TEXT + CODE, HI20, IN_DATA, 0x2000)).contains("is not the address"));
    assert!(one(rel(TEXT + CODE, WORD, IN_DATA, 0x900)).contains("is not the address"));
    // two addresses in one word, words that overlap, a word of the header
    let (t, d) = good();
    let twice = d.into_iter().chain([rel(DATA + STACK, WORD, IN_TEXT, 4)]).collect();
    assert!(refused(t, twice).contains("two addresses"));
    assert!(one(rel(TEXT + 8, WORD, IN_TEXT, 0)).contains("Moves"), "the header is the loader's");
}

#[test]
fn constants_and_missing_symbols_do_not_move_and_the_link_scripts_own_do() {
    // `lui` of a constant: the word is not the app's address, whatever it is
    let still = vec![rel(TEXT + 28, HI20, CONSTANT, 0), rel(TEXT + 32, WORD, WEAK, 0)];
    assert_eq!(app(&build(&still, &[])).unwrap().moves, Some((0, 8)));
    // `_image_end` is absolute to the linker and lies in the app
    assert!(refused(vec![rel(TEXT + 28, WORD, END, 0)], vec![]).contains("is not the address"));
}

#[test]
fn a_file_the_badge_refuses_makes_no_app() {
    let (t, d) = good();
    let b = build(&t, &d);
    let with = |at: usize, v: u8| {
        let mut f = b.clone();
        f[at] = v;
        app(&f).unwrap_err()
    };
    let e = with(52 + 24, 7);
    assert!(e.contains("loader refuses") && e.contains("Perm"), "code that can be written: {e}");
    assert!(with(16, 3).contains("loader refuses"), "not linked at an address");
    // damaged files: an error, never a panic
    // (the last words of the last section header say nothing)
    for cut in (0..b.len() - 16).step_by(7) {
        assert!(app(&b[..cut]).is_err(), "cut at {cut}");
    }
}
