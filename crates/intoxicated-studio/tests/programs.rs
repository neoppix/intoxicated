//! Builds real Windows programs with clang and runs them.
//!
//! Needs clang 19 and lld from the llvm19 package, and a directory with
//! Microsoft's vcruntime140.dll and ucrtbase.dll as Studio ships them, named
//! in INTOXICATED_STUDIO_DIR. The tests that need it are ignored by default:
//!
//!   INTOXICATED_STUDIO_DIR=... cargo test -p intoxicated-studio --release -- --include-ignored

#![cfg(all(target_os = "freebsd", target_arch = "x86_64"))]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

fn tool(cmd: &mut Command) {
    let o = cmd.output().unwrap_or_else(|e| panic!("{cmd:?}: {e}"));
    assert!(o.status.success(), "{cmd:?}\n{}", String::from_utf8_lossy(&o.stderr));
}

fn import_library(dir: &Path, dll: &str, names: &[&str]) -> PathBuf {
    let def = dir.join(format!("{dll}.def"));
    std::fs::write(&def, format!("LIBRARY {dll}\nEXPORTS\n{}\n", names.join("\n"))).unwrap();
    let lib = dir.join(format!("{dll}.lib"));
    tool(Command::new("llvm-dlltool19").args(["-m", "i386:x86-64", "-d"]).arg(&def).arg("-l").arg(&lib));
    lib
}

fn build(name: &str) -> PathBuf {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/pe");
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let header = std::fs::read_to_string(src.join("win.h")).unwrap();
    let names: Vec<&str> = header.lines().filter_map(|l| l.strip_prefix("IMP ")?.split_once("__stdcall ")?.1.split('(').next()).collect();
    let own = std::fs::read_to_string(src.join(format!("{name}.cpp"))).unwrap();
    let more = own.lines().filter_map(|l| l.strip_prefix("IMP ")?.split_once("__stdcall ")?.1.split('(').next());
    let k = import_library(&dir, "kernel32.dll", &names.into_iter().chain(more).collect::<Vec<_>>());
    let names: Vec<&str> = own.lines().filter_map(|l| l.strip_prefix("NET ")?.split_once("__stdcall ")?.1.split('(').next()).collect();
    let n = import_library(&dir, "ws2_32.dll", &names);
    let v = import_library(&dir, "vcruntime140.dll", &["_CxxThrowException", "__CxxFrameHandler3", "__C_specific_handler", "__std_terminate", "memset", "memcpy"]);
    let mut objs = Vec::new();
    for f in [format!("{name}.cpp"), "support.s".into()] {
        let o = dir.join(&f).with_extension("obj");
        tool(
            Command::new("clang19")
                .args(["--target=x86_64-pc-windows-msvc", "-O2", "-fexceptions", "-fcxx-exceptions", "-fasync-exceptions", "-fms-extensions"])
                .args(["-fno-threadsafe-statics", "-std=c++17", "-Wno-everything", "-Wno-unused-command-line-argument", "-c"])
                .arg(src.join(&f))
                .arg("-o")
                .arg(&o),
        );
        objs.push(o);
    }
    let exe = dir.join(format!("{name}.exe"));
    let mut l = Command::new("lld-link19");
    l.args(["/nodefaultlib", "/entry:start", "/subsystem:console", "/stack:2097152"]).arg(format!("/out:{}", exe.display()));
    tool(l.args(&objs).arg(k).arg(n).arg(v));
    exe
}

fn run(exe: &Path) -> Output {
    let studio = std::env::var("INTOXICATED_STUDIO_DIR").expect("INTOXICATED_STUDIO_DIR is not set");
    let mut c = Command::new(env!("CARGO_BIN_EXE_intoxicated-studio"))
        .arg("--data")
        .arg(exe.parent().unwrap().join("data"))
        .args(["--lib-dir", &studio])
        .arg(exe)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    for _ in 0..600 {
        if c.try_wait().unwrap().is_some() {
            return c.wait_with_output().unwrap();
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    c.kill().unwrap();
    let o = c.wait_with_output().unwrap();
    panic!("{} hung\n{}{}", exe.display(), String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
}

fn passes(name: &str, checks: usize) {
    let o = run(&build(name));
    let out = String::from_utf8_lossy(&o.stdout);
    println!("{out}");
    assert!(o.status.success(), "{:?}\n{out}{}", o.status, String::from_utf8_lossy(&o.stderr));
    assert_eq!(out.lines().filter(|l| l.starts_with("ok ")).count(), checks, "{out}");
}

#[test]
#[ignore = "needs clang 19 and INTOXICATED_STUDIO_DIR"]
fn exceptions() {
    passes("exceptions", 18);
}

#[test]
#[ignore = "needs clang 19 and INTOXICATED_STUDIO_DIR"]
fn threads() {
    passes("threads", 18);
}

#[test]
#[ignore = "needs clang 19 and INTOXICATED_STUDIO_DIR"]
fn sockets() {
    passes("sockets", 24);
}

#[test]
#[ignore = "needs clang 19 and INTOXICATED_STUDIO_DIR"]
fn pipes() {
    passes("pipes", 13);
}
