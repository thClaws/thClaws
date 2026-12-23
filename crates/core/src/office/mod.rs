pub mod apps;
pub mod fixup;

const USAGE: &str = "usage: thclaws office-fixup [--thai-distribute] <file.docx|.xlsx|.pptx>...\n  --thai-distribute  justified Thai paragraphs in a .docx become Word's Thai distributed";

/// `thclaws office-fixup [--thai-distribute] <file>...`: the same Thai fixup the engine applies
/// after an office app saves, for callers outside the engine (the AI Suite's
/// office service), so they run this code rather than a port of it. Handled
/// before clap so it needs no config, keys or policy. Prints `fixed` or
/// `unchanged` per file; exits 1 if any file failed.
pub fn maybe_handle_fixup_subcommand() {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new("office-fixup")) {
        return;
    }
    let mut opts = fixup::FixupOptions::default();
    let mut files: Vec<std::path::PathBuf> = Vec::new();
    for a in args {
        if a == "-h" || a == "--help" {
            eprintln!("{USAGE}");
            std::process::exit(0);
        } else if a == "--thai-distribute" {
            opts.thai_distribute = true;
        } else {
            files.push(a.into());
        }
    }
    if files.is_empty() {
        eprintln!("{USAGE}");
        std::process::exit(2);
    }
    let mut failed = false;
    for f in &files {
        match fixup::fixup_file(f, &opts) {
            Ok(true) => println!("fixed {}", f.display()),
            Ok(false) => println!("unchanged {}", f.display()),
            Err(e) => {
                eprintln!("error {}: {e}", f.display());
                failed = true;
            }
        }
    }
    std::process::exit(i32::from(failed));
}
