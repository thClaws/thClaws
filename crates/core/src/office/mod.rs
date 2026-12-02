pub mod apps;
pub mod fixup;

/// `thclaws office-fixup <file>...`: the same Thai fixup the engine applies
/// after an office app saves, for callers outside the engine (the AI Suite's
/// office service), so they run this code rather than a port of it. Handled
/// before clap so it needs no config, keys or policy. Prints `fixed` or
/// `unchanged` per file; exits 1 if any file failed.
pub fn maybe_handle_fixup_subcommand() {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new("office-fixup")) {
        return;
    }
    let files: Vec<std::path::PathBuf> = args.map(Into::into).collect();
    if files.is_empty() || files.iter().any(|f| f == "-h" || f == "--help") {
        eprintln!("usage: thclaws office-fixup <file.docx|.xlsx|.pptx>...");
        std::process::exit(if files.is_empty() { 2 } else { 0 });
    }
    let opts = fixup::FixupOptions::default();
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
