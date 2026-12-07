//! `lichen-pack <app.elf> <app.bin> [-o <app.manifest>]`: checks an app build and writes its manifest blob.
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (elf, bin, out) = match args.as_slice() {
        [e, b] => (e, b, None),
        [e, b, o, p] if o == "-o" => (e, b, Some(p)),
        _ => {
            eprintln!("usage: lichen-pack <app.elf> <app.bin> [-o <app.manifest>]");
            return ExitCode::from(2);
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
