//! The linker `dev watch` gives rustc. It runs the toolchain's own linker with the inputs in an
//! order that keeps every function of the base at the same place in the WASM, whatever the patch
//! crate holds. The Native Host compiles only the functions whose bytes changed, and a function
//! that calls a moved function has changed bytes.
use std::ffi::OsStr;
use std::path::Path;

/// The file names rustc gives the libraries of the base and the patch crate start with these.
const BASE: &str = "liblyracore_module-";
const PATCH: &str = "liblyracore_hot-";

/// rustc writes its arguments to a file, one quoted argument per line, when they are too long
/// for a command line.
fn expand(args: Vec<String>) -> std::io::Result<Vec<String>> {
    let mut out = Vec::new();
    for arg in args {
        let Some(file) = arg.strip_prefix('@') else {
            out.push(arg);
            continue;
        };
        for line in std::fs::read_to_string(file)?.lines() {
            let line = line
                .strip_prefix('"')
                .and_then(|line| line.strip_suffix('"'))
                .unwrap_or(line);
            let mut arg = String::new();
            let mut chars = line.chars();
            while let Some(next) = chars.next() {
                arg.push(if next == '\\' {
                    chars.next().unwrap_or('\\')
                } else {
                    next
                });
            }
            out.push(arg);
        }
    }
    Ok(out)
}

fn library(arg: &str, prefix: &str) -> bool {
    arg.ends_with(".rlib")
        && Path::new(arg)
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| name.starts_with(prefix))
}

/// The base is loaded whole and in its own order, so no other input decides which of its
/// functions come first. The patch crate is loaded last, so what it adds goes after everything.
pub fn ordered(args: Vec<String>) -> Vec<String> {
    let (patch, rest): (Vec<String>, Vec<String>) =
        args.into_iter().partition(|arg| library(arg, PATCH));
    let mut out = Vec::new();
    for arg in rest {
        if library(&arg, BASE) {
            out.extend([
                "--whole-archive".to_owned(),
                arg,
                "--no-whole-archive".to_owned(),
            ]);
        } else {
            out.push(arg);
        }
    }
    let after = out
        .iter()
        .rposition(|arg| arg.ends_with(".rlib") || arg == "--no-whole-archive")
        .map_or(0, |at| at + 1);
    let patch = std::iter::once("--whole-archive".to_owned())
        .chain(patch)
        .chain(["--no-whole-archive".to_owned()]);
    out.splice(after..after, patch);
    out
}

/// Runs the linker at `lld` and returns its exit code.
pub fn run(lld: &OsStr, args: Vec<String>) -> i32 {
    let args = match expand(args) {
        Ok(args) => ordered(args),
        Err(error) => {
            eprintln!("lyracore: cannot read the linker arguments: {error}");
            return 1;
        }
    };
    // The linker reads its flavor from the command line, and the rest from a file of any length.
    let (flavor, rest) = match args.iter().position(|arg| arg == "-flavor") {
        Some(at) if at + 1 < args.len() => {
            let mut rest = args.clone();
            let flavor: Vec<String> = rest.drain(at..at + 2).collect();
            (flavor, rest)
        }
        _ => (Vec::new(), args),
    };
    let quoted: String = rest
        .iter()
        .map(|arg| format!("\"{}\"\n", arg.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect();
    let file = match tempfile::NamedTempFile::new().and_then(|mut file| {
        std::io::Write::write_all(&mut file, quoted.as_bytes())?;
        Ok(file)
    }) {
        Ok(file) => file,
        Err(error) => {
            eprintln!("lyracore: cannot write the linker arguments: {error}");
            return 1;
        }
    };
    match std::process::Command::new(lld)
        .args(flavor)
        .arg(format!("@{}", file.path().display()))
        .status()
    {
        Ok(status) => status.code().unwrap_or(1),
        Err(error) => {
            eprintln!("lyracore: cannot run {}: {error}", Path::new(lld).display());
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_base_loads_whole_and_the_patch_crate_loads_last() {
        let args = [
            "-flavor",
            "wasm",
            "top.o",
            "deps/liblyracore_hot-1.rlib",
            "deps/liblyracore_module-2.rlib",
            "deps/libstd-3.rlib",
            "-o",
            "out.wasm",
        ];
        let ordered = ordered(args.iter().map(ToString::to_string).collect());
        assert_eq!(
            ordered,
            [
                "-flavor",
                "wasm",
                "top.o",
                "--whole-archive",
                "deps/liblyracore_module-2.rlib",
                "--no-whole-archive",
                "deps/libstd-3.rlib",
                "--whole-archive",
                "deps/liblyracore_hot-1.rlib",
                "--no-whole-archive",
                "-o",
                "out.wasm"
            ]
        );
    }

    #[test]
    fn arguments_in_a_file_are_read_as_rustc_wrote_them() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), "\"-o\"\n\"a \\\"b\\\" \\\\c\"\n").unwrap();
        let args = expand(vec![
            "-flavor".into(),
            format!("@{}", file.path().display()),
        ])
        .unwrap();
        assert_eq!(args, ["-flavor", "-o", "a \"b\" \\c"]);
    }
}
