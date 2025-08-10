use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};


// --- NEW: pretty timestamp via chrono ---
use chrono::{SecondsFormat, Utc};

// ===== Logging (readable TSV) =====

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Open logfile.txt safely and write header if empty/new.
/// Refuses to write if logfile.txt is a symlink.
fn open_log() -> io::Result<File> {
    let log_path = Path::new("logfile.txt");
    if fs::symlink_metadata(log_path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        eprintln!("[warn] logfile.txt is a symlink; logging disabled.");
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "logfile is a symlink",
        ));
    }

    // Create/append and add header if file is empty
    let mut f = OpenOptions::new().create(true).append(true).open(log_path)?;
    let need_header = fs::metadata(log_path).map(|m| m.len() == 0).unwrap_or(true);
    if need_header {
        writeln!(f, "time\tlevel\taction\tsrc\tdst\tstatus\tdetail")?;
    }
    Ok(f)
}

/// Write a single TSV line. Tabs/newlines in detail are normalized.
fn log_tsv(
    level: &str,
    action: &str,
    src: Option<&Path>,
    dst: Option<&Path>,
    status: &str,
    detail: &str,
) {
    let src_s = src.map(|p| p.display().to_string()).unwrap_or_default();
    let dst_s = dst.map(|p| p.display().to_string()).unwrap_or_default();
    let clean = detail.replace('\t', " ").replace('\n', " ").replace('\r', " ");
    if let Ok(mut f) = open_log() {
        let _ = writeln!(
            f,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}",
            now_iso(),
            level,
            action,
            src_s,
            dst_s,
            status,
            clean
        );
    }
}

// ===== Filename / path validation =====

/// Accept only a simple file name (no directories, no prefixes, no ..).
fn validate_filename_only(input: &str) -> io::Result<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty filename"));
    }
    if trimmed.len() > 200 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "filename too long",
        ));
    }
    let p = Path::new(trimmed);
    let mut comps = p.components();

    // First and only component must be Normal("name")
    let first = match comps.next() {
        Some(Component::Normal(os)) => os.to_string_lossy().into_owned(),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "filename must not contain directories or prefixes",
            ))
        }
    };
    if comps.next().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "filename must not contain path separators",
        ));
    }
    if first == "." || first == ".." {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid filename",
        ));
    }
    Ok(first)
}

/// Resolve into current directory after validation.
fn in_cwd(name: &str) -> io::Result<PathBuf> {
    let cwd = env::current_dir()?.canonicalize()?;
    Ok(cwd.join(name))
}

/// Ensure the path points to a regular file and is not a symlink.
fn require_regular_nosymlink(p: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(p)?;
    if meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "symlink not allowed",
        ));
    }
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(())
}

/// Build "<name>.bak" next to the file (append; do not replace extension).
fn bak_path_for(p: &Path) -> io::Result<PathBuf> {
    let fname = p
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad filename"))?;
    let mut s = fname.to_string_lossy().into_owned();
    s.push_str(".bak");
    Ok(p.with_file_name(s))
}

// ===== Operations =====

fn backup_file(filename: &str) -> io::Result<PathBuf> {
    let name = validate_filename_only(filename)?;
    let src = in_cwd(&name)?;
    if !src.exists() {
        let e = io::Error::new(io::ErrorKind::NotFound, "source file does not exist");
        log_tsv("ERROR", "backup", Some(&src), None, "error", &e.to_string());
        return Err(e);
    }
    require_regular_nosymlink(&src)?;

    let bak = bak_path_for(&src)?;
    if bak.exists() {
        let e = io::Error::new(io::ErrorKind::AlreadyExists, "backup already exists");
        log_tsv("ERROR", "backup", Some(&src), Some(&bak), "error", &e.to_string());
        return Err(e);
    }

    fs::copy(&src, &bak)?;
    log_tsv("INFO", "backup", Some(&src), Some(&bak), "ok", "created");
    Ok(bak)
}

fn restore_file(filename: &str) -> io::Result<PathBuf> {
    let name = validate_filename_only(filename)?;
    let dst = in_cwd(&name)?;
    let bak = bak_path_for(&dst)?;
    if !bak.exists() {
        let e = io::Error::new(io::ErrorKind::NotFound, "backup file does not exist");
        log_tsv("ERROR", "restore", Some(&bak), Some(&dst), "error", &e.to_string());
        return Err(e);
    }
    require_regular_nosymlink(&bak)?;

    // If destination exists and is a symlink, refuse.
    if dst.exists() {
        if fs::symlink_metadata(&dst)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            let e = io::Error::new(io::ErrorKind::PermissionDenied, "target is a symlink");
            log_tsv("ERROR", "restore", Some(&bak), Some(&dst), "error", &e.to_string());
            return Err(e);
        }
    }

    // Atomic-ish: write to tmp in same dir, then rename over.
    let tmp = dst.with_extension("tmprestore");
    let mut in_f = File::open(&bak)?;
    let mut out_f = File::create(&tmp)?;
    std::io::copy(&mut in_f, &mut out_f)?;

    match fs::rename(&tmp, &dst) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            fs::remove_file(&dst)?;
            fs::rename(&tmp, &dst)?;
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            log_tsv("ERROR", "restore", Some(&bak), Some(&dst), "error", &e.to_string());
            return Err(e);
        }
    }

    log_tsv("INFO", "restore", Some(&bak), Some(&dst), "ok", "restored");
    Ok(dst)
}

fn delete_file(filename: &str, confirm_input: Option<&str>) -> io::Result<()> {
    let name = validate_filename_only(filename)?;
    let target = in_cwd(&name)?;
    if !target.exists() {
        let e = io::Error::new(io::ErrorKind::NotFound, "file does not exist");
        log_tsv("ERROR", "delete", Some(&target), None, "error", &e.to_string());
        return Err(e);
    }
    require_regular_nosymlink(&target)?;

    let confirmed = match confirm_input {
        Some(s) => s.eq_ignore_ascii_case("yes"),
        None => {
            print!("Are you sure you want to delete {}? (yes/no): ", target.display());
            let _ = io::stdout().flush();
            let mut input = String::new();
            io::stdin().read_line(&mut input)?;
            input.trim().eq_ignore_ascii_case("yes")
        }
    };

    if confirmed {
        fs::remove_file(&target)?;
        log_tsv("INFO", "delete", Some(&target), None, "ok", "deleted");
        Ok(())
    } else {
        log_tsv("INFO", "delete", Some(&target), None, "cancelled", "user declined");
        Err(io::Error::new(
            io::ErrorKind::Other,
            "deletion not confirmed",
        ))
    }
}

// ===== CLI / main =====

fn run_interactive() -> i32 {
    println!("Please enter your file name:");
    let mut filename = String::new();
    if io::stdin().read_line(&mut filename).is_err() {
        eprintln!("Error: failed to read filename");
        return 1;
    }
    let filename = filename.trim();

    println!("Please enter your command (backup, restore, delete):");
    let mut command = String::new();
    if io::stdin().read_line(&mut command).is_err() {
        eprintln!("Error: failed to read command");
        return 1;
    }
    let command = command.trim().to_lowercase();

    let res = match command.as_str() {
        "backup" => backup_file(filename).map(|p| format!("Your backup created: {}", p.display())),
        "restore" => restore_file(filename).map(|p| format!("File restored: {}", p.display())),
        "delete" => delete_file(filename, None).map(|_| "File deleted.".to_string()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unknown command",
        )),
    };

    match res {
        Ok(msg) => {
            println!("{}", msg);
            0
        }
        Err(e) => {
            eprintln!("Error: {}", e);
            1
        }
    }
}

fn print_usage(program: &str) {
    eprintln!("Usage: {p} <filename> <backup|restore|delete> [--yes]
Examples:
  {p} sample.txt backup
  {p} sample.txt restore
  {p} sample.txt delete --yes", p = program);
}

fn run_args(args: &[String]) -> i32 {
    if args.len() < 3 || args.len() > 4 {
        print_usage(&args[0]);
        return 1;
    }
    let filename = &args[1];
    let command = args[2].to_lowercase();
    let confirm = if args.len() == 4 && args[3] == "--yes" {
        Some("yes")
    } else {
        None
    };

    let res = match command.as_str() {
        "backup" => backup_file(filename).map(|p| format!("Backup created: {}", p.display())),
        "restore" => restore_file(filename).map(|p| format!("Restored: {}", p.display())),
        "delete" => delete_file(filename, confirm).map(|_| "File deleted.".to_string()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unknown command",
        )),
    };

    match res {
        Ok(msg) => {
            println!("{}", msg);
            0
        }
        Err(e) => {
            eprintln!("Error: {}", e);
            1
        }
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let code = if args.len() == 1 {
        run_interactive()
    } else {
        run_args(&args)
    };
    std::process::exit(code);
}