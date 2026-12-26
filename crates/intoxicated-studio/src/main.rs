//! intoxicated-studio: start Roblox Studio, or any one program for testing.

use intoxicated_studio::{abi, diag, dll, fault, modules, trace};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const USAGE: &str = "usage: intoxicated-studio [--data DIR] [--lib-dir DIR]... PROGRAM.exe [ARGUMENTS]
       intoxicated-studio --coverage

  --data DIR     where drive C: lives (default ~/.local/share/intoxicated/studio)
  --lib-dir DIR  another place to look for DLLs
  --coverage     count the implemented Windows functions by fidelity";

struct Options {
    data: PathBuf,
    dirs: Vec<PathBuf>,
    program: PathBuf,
    args: Vec<String>,
}

fn parse() -> Option<Options> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let share = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".local/share"));
    let mut o = Options { data: share.join("intoxicated/studio"), dirs: vec![], program: PathBuf::new(), args: vec![] };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--data" => o.data = it.next()?.into(),
            "--lib-dir" => o.dirs.push(it.next()?.into()),
            _ if a.starts_with("--") => return None,
            _ => {
                o.program = a.into();
                o.args = it.collect();
                return Some(o);
            }
        }
    }
    None
}

/// Lays out drive C: and tells the Windows side about it.
fn prepare(o: &Options) -> std::io::Result<()> {
    let c = o.data.join("c");
    let user = "C:\\Users\\studio";
    for d in ["Windows/System32", "Temp", "ProgramData", "Program Files", "Users/studio/AppData/Local", "Users/studio/AppData/Roaming"] {
        std::fs::create_dir_all(c.join(d))?;
    }
    dll::file::mount("C:", &c);
    dll::file::mount("Z:", Path::new("/"));
    let app = o.program.parent().unwrap_or(Path::new("."));
    let app = if app.as_os_str().is_empty() { Path::new(".") } else { app };
    dll::file::mount("C:\\Studio", app);
    if let Some(h) = std::env::var_os("HOME") {
        let h = PathBuf::from(h);
        for d in ["Documents", "Desktop", "Downloads", "Pictures", "Music", "Videos"] {
            let n = h.join(d);
            if n.is_dir() {
                dll::file::mount(&format!("{user}\\{d}"), &n);
            } else {
                std::fs::create_dir_all(c.join("Users/studio").join(d))?;
            }
        }
    }
    dll::reg::open(o.data.join("registry.txt"));
    dll::security::open(o.data.join("credentials"));
    dll::file::set_cwd("C:\\Studio");
    let tmp = dll::file::TEMP.trim_end_matches('\\');
    for (k, v) in [
        ("SystemRoot", "C:\\Windows"), ("windir", "C:\\Windows"), ("SystemDrive", "C:"), ("ComSpec", "C:\\Windows\\System32\\cmd.exe"),
        ("PATH", "C:\\Windows\\System32;C:\\Windows"), ("PATHEXT", ".COM;.EXE;.BAT;.CMD"), ("OS", "Windows_NT"),
        ("USERPROFILE", user), ("HOMEDRIVE", "C:"), ("HOMEPATH", "\\Users\\studio"), ("USERNAME", "studio"), ("USERDOMAIN", "FREEBSD"),
        ("COMPUTERNAME", "FREEBSD"), ("APPDATA", "C:\\Users\\studio\\AppData\\Roaming"), ("LOCALAPPDATA", "C:\\Users\\studio\\AppData\\Local"),
        ("ProgramData", "C:\\ProgramData"), ("ProgramFiles", "C:\\Program Files"), ("TEMP", tmp), ("TMP", tmp), ("PROCESSOR_ARCHITECTURE", "AMD64"),
    ] {
        dll::system::set_env(k, Some(v));
    }
    dll::system::set_env("NUMBER_OF_PROCESSORS", Some(&intoxicated_studio::teb::cpus().to_string()));
    // Qt draws text with the FreeType it carries instead of asking GDI.
    dll::system::set_env("QT_QPA_PLATFORM", Some("windows:fontengine=freetype"));
    dll::reg::set_fonts(intoxicated_studio::win::gdi::registry_fonts());
    let _ = dll::net::POST.set(intoxicated_studio::win::msg::post_from_anywhere);
    // Anything named WIN_* is passed through without the prefix.
    for (k, v) in std::env::vars() {
        if let Some(k) = k.strip_prefix("WIN_") {
            dll::system::set_env(k, Some(&v));
        }
    }
    Ok(())
}

fn quote(a: &str) -> String {
    if a.is_empty() || a.contains([' ', '\t', '"']) {
        format!("\"{}\"", a.replace('"', "\\\""))
    } else {
        a.into()
    }
}

fn run(o: &Options) -> ExitCode {
    let name = o.program.file_name().unwrap_or_default().to_string_lossy().into_owned();
    modules::add_dir(o.program.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")));
    o.dirs.iter().for_each(|d| modules::add_dir(d));
    let line: Vec<String> = std::iter::once(format!("C:\\Studio\\{name}")).chain(o.args.iter().cloned()).map(|a| quote(&a)).collect();
    dll::system::set_command_line(&line.join(" "));
    intoxicated_studio::shared::announce(&format!("C:\\Studio\\{name}"));
    let start = std::time::Instant::now();
    let m = match modules::load_main(&name) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(1);
        }
    };
    trace!("modules", "{} modules ready after {} ms, entering {}", modules::list().len(), start.elapsed().as_millis(), m.name);
    if diag::on("missing") { trace!("missing", "{}", modules::unresolved_summary()) }
    modules::run_tls_callbacks(m, 1);
    // SAFETY: the entry point of a loaded and bound program, on a prepared thread.
    let code = unsafe { abi::thread_run(m.base + m.entry, intoxicated_studio::teb::peb(), 0, 0) } as u32;
    trace!("threads", "main thread returned {code:#x}");
    ExitCode::from(code as u8)
}

fn main() -> ExitCode {
    if std::env::args().nth(1).as_deref() == Some("--coverage") {
        let [f, p, o] = dll::library::coverage();
        println!("full {f}, partial {p}, optional {o}");
        return ExitCode::SUCCESS;
    }
    let Some(o) = parse() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    if let Err(e) = prepare(&o) {
        eprintln!("cannot prepare {}: {e}", o.data.display());
        return ExitCode::from(1);
    }
    fault::install();
    dll::file::install_std();
    let _ = diag::on("");
    intoxicated_studio::win::control::start();
    dll::thread::with_thread(64 << 20, || run(&o))
}
