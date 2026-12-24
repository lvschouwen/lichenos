//! `lichen-pack app <the ELF cargo built> ...`: the app as the badge takes it, in one step (#756).
//! `lichen-pack <app.elf> <app.bin> [-o <app.manifest>]`: checks an app build and writes its manifest blob.
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("app") {
        return app_cmd(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("package") {
        return package_cmd(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("publisher-id") {
        return publisher_cmd(&args[1..]);
    }
    let (elf, bin, out) = match args.as_slice() {
        [e, b] => (e, b, None),
        [e, b, o, p] if o == "-o" => (e, b, Some(p)),
        _ => {
            eprintln!("usage: lichen-pack <app.elf> <app.bin> [-o <app.manifest>]");
            return usage();
        }
    };
    let read = |p: &String| std::fs::read(p).map_err(|e| format!("{p}: {e}"));
    let result = (|| {
        let (elf, bin) = (read(elf)?, read(bin)?);
        let packed = lichen_pack::pack(&elf, &bin)?;
        if let Some(o) = out {
            std::fs::write(o, &packed.blob).map_err(|e| format!("{o}: {e}"))?;
        }
        Ok::<_, String>(packed.summary)
    })();
    match result {
        Ok(s) => {
            println!("{s}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("lichen-pack: {e}");
            ExitCode::FAILURE
        }
    }
}

const PACKAGE_USAGE: &str = "usage: lichen-pack app <the ELF cargo built> [--elf <app.elf>] [-o <app.pkg> --seed-file <file> --title <title> [--icon <file>] [--min-abi <n>]]\n       lichen-pack package <app.elf> <app.bin> --seed-file <file> --title <title> [--icon <file>] [--min-abi <n>] -o <app.pkg>\n       lichen-pack publisher-id --seed-file <file>";

/// `--flag value` pairs after the two positional paths.
fn flags(args: &[String]) -> Option<std::collections::HashMap<&str, &str>> {
    let mut m = std::collections::HashMap::new();
    for p in args.chunks(2) {
        let [k, v] = p else { return None };
        m.insert(k.as_str(), v.as_str());
    }
    Some(m)
}

fn fail(e: String) -> ExitCode {
    eprintln!("lichen-pack: {e}");
    ExitCode::FAILURE
}

fn seed_of(f: &std::collections::HashMap<&str, &str>) -> Result<[u8; 32], String> {
    let p = f.get("--seed-file").ok_or("--seed-file is required")?;
    lichen_pack::package::parse_seed(&std::fs::read_to_string(p).map_err(|e| format!("{p}: {e}"))?)
}

fn publisher_cmd(args: &[String]) -> ExitCode {
    let Some(f) = flags(args) else { return usage() };
    match seed_of(&f) {
        Ok(seed) => {
            let (key, id) = lichen_pack::package::publisher(seed);
            let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
            println!("publisher {} key {}", hex(&id), hex(&key.0));
            ExitCode::SUCCESS
        }
        Err(e) => fail(e),
    }
}

fn usage() -> ExitCode {
    eprintln!("{PACKAGE_USAGE}");
    ExitCode::from(2)
}

fn package_cmd(args: &[String]) -> ExitCode {
    let (Some(elf), Some(bin), Some(f)) = (args.first(), args.get(1), args.get(2..).and_then(flags)) else {
        return usage();
    };
    if !f.contains_key("--title") || !f.contains_key("-o") {
        return usage();
    }
    match (|| write_package(&read(elf)?, &read(bin)?, &f))() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => fail(e),
    }
}

fn read(p: &str) -> Result<Vec<u8>, String> {
    std::fs::read(p).map_err(|e| format!("{p}: {e}"))
}

/// Signs `elf` with the flags of `f` and writes the package.
fn write_package(elf: &[u8], bin: &[u8], f: &std::collections::HashMap<&str, &str>) -> Result<(), String> {
    let (title, out) = (f.get("--title").ok_or("--title is required")?, f.get("-o").ok_or("-o is required")?);
    let icon = f.get("--icon").map(|p| read(p)).transpose()?.unwrap_or_default();
    let min_abi = f.get("--min-abi").map(|v| v.parse::<u32>().map_err(|e| format!("--min-abi: {e}"))).transpose()?;
    let o = lichen_pack::package::Options { seed: seed_of(f)?, title, icon: &icon, min_abi };
    let pkg = lichen_pack::package::package(elf, bin, &o)?;
    std::fs::write(out, &pkg).map_err(|e| format!("{out}: {e}"))?;
    println!("{out}: {} bytes", pkg.len());
    Ok(())
}

/// What `cargo build --release` left, straight to the ELF for the badge, its package, or both.
fn app_cmd(args: &[String]) -> ExitCode {
    let (Some(built), Some(f)) = (args.first(), args.get(1..).and_then(flags)) else { return usage() };
    let known = ["--elf", "-o", "--seed-file", "--title", "--icon", "--min-abi"];
    if !(f.contains_key("--elf") || f.contains_key("-o")) || f.keys().any(|k| !known.contains(k)) {
        return usage();
    }
    let result = (|| {
        let app = lichen_pack::app::app(&read(built)?)?;
        println!("{}", lichen_pack::pack(&app.elf, &app.bin)?.summary);
        match app.moves {
            Some((words, table)) => println!("  runs at any free place: {words} words move, a table of {table} bytes"),
            None => eprintln!("lichen-pack: note: {}", lichen_pack::app::FIXED),
        }
        if let Some(out) = f.get("--elf") {
            std::fs::write(out, &app.elf).map_err(|e| format!("{out}: {e}"))?;
            println!("{out}: {} bytes", app.elf.len());
        }
        if f.contains_key("-o") {
            write_package(&app.elf, &app.bin, &f)
        } else {
            Ok(())
        }
    })();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => fail(e),
    }
}
