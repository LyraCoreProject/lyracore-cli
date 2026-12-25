//! `lyracore build`: make a Release for this machine from a Source Checkout. The layout is in
//! docs/commands.md#releases.
use crate::cmd::dev::native::prepare_host_command;
use crate::cmd::doctor;
use crate::cmd::preflight::module_command;
use crate::proc::{CommandSpec, ProcessRunner};
use crate::project::ProjectLayout;
use crate::release::{is_git_commit, Manifest, Release, LAUNCHER_SCRIPT, MODULE_FEATURES};
use crate::{Error, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[cfg(all(test, unix))]
mod schema_diagnostics;

const SCHEMA_EXTRACT_SOURCE: &str = "crates/cli/src/schema_extract.rs";
const SCHEMA_READ_LIMIT: &str = "        let keep = n.min(limit - kept.len());\n        kept.extend_from_slice(&chunk[..keep]);\n        truncated |= keep < n;";
const SCHEMA_FAILURE: &str = "\"Local module schema inspection failed{}\",\n                        inspector_diagnostics(&diagnostics)";

/// Keep the bundled CLI's existing extractor supervision and give its error the child status.
fn patch_schema_diagnostics(checkout: &Path) -> Result<()> {
    let path = checkout.join(SCHEMA_EXTRACT_SOURCE);
    let source = std::fs::read_to_string(&path)?;
    let diagnostics = include_str!("build/schema_diagnostics.rs");
    let module = format!("\nmod lyracore_diagnostics {{\n{diagnostics}\n}}\n");
    if source.ends_with(&module) {
        return Ok(());
    }

    let old_diagnostics = source.find("/// The inspector's stderr as an error message suffix");
    let inspect = source.find("/// Inspect exactly the artifact bytes");
    let (Some(old_diagnostics), Some(inspect)) = (old_diagnostics, inspect) else {
        return Err(schema_patch_error(&path));
    };
    if old_diagnostics >= inspect
        || source[..old_diagnostics].matches(SCHEMA_READ_LIMIT).count() != 1
        || source[inspect..].matches(SCHEMA_FAILURE).count() != 1
    {
        return Err(schema_patch_error(&path));
    }
    let patched = source[..old_diagnostics]
        .replace("Reads to EOF, keeping at most", "Reads to EOF, retaining the last")
        .replace(
            SCHEMA_READ_LIMIT,
            "        truncated |= lyracore_diagnostics::retain_tail(&mut kept, &chunk[..n], limit);",
        )
        + &source[inspect..].replace(
            SCHEMA_FAILURE,
            "\"{}\", lyracore_diagnostics::failure(status, &diagnostics.0, diagnostics.1)",
        )
        + &module;
    std::fs::write(path, patched)?;
    Ok(())
}

fn schema_patch_error(path: &Path) -> Error {
    Error::Process(format!(
        "cannot patch schema helper diagnostics in {}. The bundled SpacetimeDB source changed.",
        path.display()
    ))
}

const HOST_LOG_SOURCE: &str = "crates/core/src/startup.rs";
const HOST_STOP_SOURCE: &str = "crates/standalone/src/native_stop.rs";
const HOST_DISK_WRITER: &str = "    let file_fmt_layer = if let Some(logs_dir) = opts.disk_logging {\n        let roller = rolling::Builder::new()\n            .filename_prefix(LogsDir::filename_prefix(&opts.edition))";
const HOST_CONSOLE_WRITER: &str = "    let fmt_layer = tracing_subscriber::fmt::Layer::default()\n        .with_ansi(use_ansi)\n        .with_writer(std::io::stdout)\n        .event_format(format);";
const HOST_STOP_LINE: &str =
    r#"    log::info!("{signal}: stopping every Shard within {LIMIT:?}");"#;

fn patch_release_host_logs(checkout: &Path) -> Result<()> {
    use crate::cmd::dev::native::RELEASE_LOG_DIR;

    let disk_writer = format!(
        "    let release_logs = std::env::var_os({RELEASE_LOG_DIR:?}).map(PathBuf::from);\n{}",
        include_str!("build/host_disk_writer.txt").trim_end()
    );
    let console_writer = r#"    let fmt_layer = release_logs.is_none().then(|| {
        tracing_subscriber::fmt::Layer::default()
            .with_ansi(use_ansi)
            .with_writer(std::io::stdout)
            .event_format(format)
    });"#;
    let stop_line = format!(
        "    if std::env::var_os({RELEASE_LOG_DIR:?}).is_some() {{\n        use std::io::Write as _;\n        let _ = writeln!(std::io::stdout().lock(), \"{{signal}}: stopping every Shard within {{LIMIT:?}}\");\n    }}\n{HOST_STOP_LINE}"
    );

    for (name, replacements) in [
        (
            HOST_LOG_SOURCE,
            vec![
                (HOST_DISK_WRITER, disk_writer.as_str()),
                (HOST_CONSOLE_WRITER, console_writer),
            ],
        ),
        (HOST_STOP_SOURCE, vec![(HOST_STOP_LINE, stop_line.as_str())]),
    ] {
        let path = checkout.join(name);
        let old = std::fs::read_to_string(&path)?;
        let mut source = old.clone();
        for (original, patched) in replacements {
            if source.contains(patched) {
                continue;
            }
            if source.matches(original).count() != 1 {
                return Err(Error::Process(format!(
                    "cannot enable Release log rotation in {}. The Host source changed.",
                    path.display()
                )));
            }
            source = source.replace(original, patched);
        }
        if source != old {
            std::fs::write(path, source)?;
        }
    }
    Ok(())
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct BuildOptions {
    pub version: Option<String>,
    pub out: Option<String>,
    pub editor: Option<String>,
}

/// `datascripts/bun-downloads.json`: the Bun each platform's Release ships, pinned by digest.
#[derive(Deserialize)]
struct BunDownloads {
    version: String,
    license_sha256: String,
    assets: BTreeMap<String, BunAsset>,
}

#[derive(Deserialize)]
struct BunAsset {
    name: String,
    sha256: String,
}

const BUN_DOWNLOADS: &str = "datascripts/bun-downloads.json";

/// The Datascript toolchain a Release carries, without tests or local output.
const DATASCRIPT_ENTRIES: [&str; 6] = [
    "package.json",
    "bun.lock",
    "tsconfig.json",
    "lib",
    "runtime-scripts",
    "src",
];

/// Release CI passes the same checkout that completed the Packages compatibility checks.
fn official_packages_commit(
    root: &Path,
    runner: &dyn ProcessRunner,
    checkout: &Path,
) -> Result<String> {
    let dir = root.join(checkout);
    if !dir.join(".git").try_exists()? {
        return Err(Error::State(format!(
            "{} is not an Official Packages checkout",
            dir.display()
        )));
    }
    let response = runner.run_and_wait(
        &CommandSpec::new("git")
            .arg("rev-parse")
            .arg("--verify")
            .arg("HEAD")
            .cwd(&dir),
    )?;
    let commit = response.trim();
    if !is_git_commit(commit) {
        return Err(Error::State(format!(
            "invalid Official Packages commit from {}",
            dir.display()
        )));
    }
    Ok(commit.to_owned())
}

const EDITOR_FILES: [(&str, &str); 3] = [
    ("Meld", Release::EDITOR),
    ("LICENSE", "licenses/Meld-LICENSE"),
    (
        "THIRD_PARTY_NOTICES.md",
        "licenses/Meld-THIRD_PARTY_NOTICES.md",
    ),
];

/// Returns the archive it wrote.
pub fn run(
    project: &ProjectLayout,
    runner: &dyn ProcessRunner,
    options: &BuildOptions,
) -> Result<PathBuf> {
    let editor = options.editor.as_ref().map(|dir| project.root.join(dir));
    if let Some(dir) = &editor {
        for (file, _) in EDITOR_FILES {
            let path = dir.join(file);
            if !path.is_file() {
                return Err(Error::Usage(format!(
                    "`build --editor` requires the file {}",
                    path.display()
                )));
            }
        }
    }
    let (os, arch, glibc) = host_platform(runner)?;
    let core_commit = runner
        .run_and_wait(
            &CommandSpec::new("git")
                .arg("rev-parse")
                .arg("HEAD")
                .cwd(&project.root),
        )?
        .trim()
        .to_string();
    let version = match &options.version {
        Some(version) => version.clone(),
        None => format!("custom-{}", &core_commit[..core_commit.len().min(8)]),
    };
    validate_version(&version)?;
    let manifest = Manifest {
        version,
        core_commit,
        os,
        arch,
        glibc,
        module_features: MODULE_FEATURES.iter().map(|f| f.to_string()).collect(),
        packages: rust_packages(project)?,
        official_packages_commit: std::env::var_os("LYRACORE_OFFICIAL_PACKAGES")
            .map(|checkout| official_packages_commit(&project.root, runner, Path::new(&checkout)))
            .transpose()?,
    };
    let bun = bun_download(project, &manifest.platform())?;
    doctor::require_python(runner, crate::cmd::doctor::HOST_BUILD_NEEDS_PYTHON)?;
    doctor::ensure_host_toolchain(project, runner)?;
    let channel = doctor::host_channel(project)?;

    let out = options.out.as_ref().map_or_else(
        || project.root.join("target/lyracore-release"),
        PathBuf::from,
    );
    let name = manifest.archive_name();
    let stage = out.join(&name);
    if stage.exists() {
        std::fs::remove_dir_all(&stage)?;
    }
    for dir in ["bin", Release::TOOLS_DIR, "share/importer", "licenses"] {
        std::fs::create_dir_all(stage.join(dir))?;
    }
    let tools = stage.join(Release::TOOLS_DIR);
    println!(
        "Building LyraCore {} for {} into {}",
        manifest.version,
        manifest.platform(),
        stage.display()
    );
    if !manifest.packages.is_empty() {
        println!(
            "Compiling the Rust of these Packages into the Module: {}",
            manifest.packages.join(", ")
        );
    }

    println!("== Module ({})", MODULE_FEATURES.join(", "));
    runner.run_streaming(
        &module_command(project, "cargo")
            .arg("build")
            .arg("--locked")
            .arg("--release")
            .arg("--target")
            .arg("wasm32-unknown-unknown")
            .arg("-p")
            .arg(ProjectLayout::MODULE_PACKAGE)
            .arg(format!("--features={}", MODULE_FEATURES.join(","))),
    )?;
    let target = target_dir(project, runner)?;
    let wasm = stage.join("share/module.wasm");
    copy(
        &target.join("wasm32-unknown-unknown/release/lyracore_module.wasm"),
        &wasm,
    )?;

    println!("== importer and Package checker");
    runner.run_streaming(
        &CommandSpec::new("cargo")
            .arg("build")
            .arg("--locked")
            .arg("--release")
            .arg("-p")
            .arg("lyracore-importer")
            .arg("--bin")
            .arg("lyracore-importer")
            .arg("-p")
            .arg("lyracore-package-delta")
            .arg("--bin")
            .arg("lyracore-delta-check")
            .cwd(&project.root),
    )?;
    for binary in ["lyracore-importer", "lyracore-delta-check"] {
        copy(&target.join("release").join(binary), &tools.join(binary))?;
    }

    println!("== Native Host and SpacetimeDB CLI");
    let checkout = project.host_checkout();
    runner.run_streaming(&prepare_host_command(project, &checkout, false))?;
    patch_schema_diagnostics(&checkout)?;
    patch_release_host_logs(&checkout)?;
    runner.run_streaming(
        &CommandSpec::new("cargo")
            .env_remove("CARGO_TARGET_DIR")
            .arg(format!("+{channel}"))
            .arg("build")
            .arg("--release")
            .arg("--locked")
            .arg("-p")
            .arg("spacetimedb-cli")
            .arg("-p")
            .arg("spacetimedb-standalone")
            // Use the Native Host profile and default job limit from prepare-host.py.
            .env(
                "CARGO_BUILD_JOBS",
                std::env::var("CARGO_BUILD_JOBS").unwrap_or_else(|_| "3".into()),
            )
            .env("CARGO_PROFILE_RELEASE_DEBUG", "0")
            .env("CARGO_PROFILE_RELEASE_LTO", "false")
            .cwd(&checkout),
    )?;
    let host_target = checkout.join("target/release");
    copy(
        &host_target.join("spacetimedb-standalone"),
        &tools.join("spacetimedb-standalone"),
    )?;
    copy(
        &host_target.join("spacetimedb-cli"),
        &tools.join("spacetime"),
    )?;
    copy(
        &checkout.join("LICENSE.txt"),
        &stage.join("licenses/SpacetimeDB-LICENSE.txt"),
    )?;

    println!("== Bun {}", bun.version);
    let downloads = project.state_dir.join("downloads");
    std::fs::create_dir_all(&downloads)?;
    let asset = &bun.assets[&manifest.platform()];
    let archive = downloads.join(format!("{}-{}.zip", asset.name, bun.version));
    fetch(
        runner,
        &format!(
            "https://github.com/oven-sh/bun/releases/download/bun-v{}/{}.zip",
            bun.version, asset.name
        ),
        &archive,
        &asset.sha256,
    )?;
    let unpacked = downloads.join(format!("bun-{}", bun.version));
    runner.run_and_wait(
        &CommandSpec::new("unzip")
            .arg("-q")
            .arg("-o")
            .arg(archive.to_string_lossy())
            .arg("-d")
            .arg(unpacked.to_string_lossy()),
    )?;
    copy(&unpacked.join(&asset.name).join("bun"), &tools.join("bun"))?;
    let bun_license = downloads.join(format!("bun-{}-LICENSE.md", bun.version));
    fetch(
        runner,
        &format!(
            "https://raw.githubusercontent.com/oven-sh/bun/bun-v{}/LICENSE.md",
            bun.version
        ),
        &bun_license,
        &bun.license_sha256,
    )?;
    copy(&bun_license, &stage.join("licenses/Bun-LICENSE.md"))?;

    println!("== Datascript toolchain");
    let datascripts = stage.join("share/datascripts");
    for entry in DATASCRIPT_ENTRIES {
        copy_tree(
            &project.datascripts_dir().join(entry),
            &datascripts.join(entry),
        )?;
    }
    runner.run_streaming(
        &CommandSpec::new(tools.join("bun").to_string_lossy())
            .arg("install")
            .arg("--frozen-lockfile")
            .cwd(&datascripts),
    )?;
    runner.run_streaming(
        &CommandSpec::new(tools.join("spacetime").to_string_lossy())
            .arg("generate")
            .arg("--lang")
            .arg("typescript")
            .arg("--bin-path")
            .arg(wasm.to_string_lossy())
            .arg("--out-dir")
            .arg(
                datascripts
                    .join(ProjectLayout::DATASCRIPT_TYPES_DIR)
                    .to_string_lossy(),
            )
            .arg("--no-config")
            .arg("-y")
            .cwd(&datascripts),
    )?;

    for file in [
        ProjectLayout::PULL_VMANGOS_FILE,
        ProjectLayout::VMANGOS_LOCK_FILE,
        ProjectLayout::IMPORT_MANIFEST_FILE,
        ProjectLayout::CLASS_SPELLS_FILE,
        ProjectLayout::VMANGOS_SOURCE_FILE,
    ] {
        copy(
            &project.importer_scripts_dir().join(file),
            &stage.join("share/importer").join(file),
        )?;
    }
    use super::packages::official::{PACKAGE_API_DOC, RELEASE_PACKAGE_API_DOC};
    copy(
        &project.root.join(PACKAGE_API_DOC),
        &stage.join(RELEASE_PACKAGE_API_DOC),
    )?;
    for file in ["LICENSE-MIT", "LICENSE-APACHE"] {
        copy(&project.root.join(file), &stage.join("licenses").join(file))?;
    }
    if let Some(dir) = &editor {
        for (file, destination) in EDITOR_FILES {
            copy(&dir.join(file), &stage.join(destination))?;
        }
        // CI artifact transfers can discard the executable bit.
        make_executable(&stage.join(Release::EDITOR))?;
    }
    let notices = |action: &str, dir: &Path| -> Result<()> {
        runner.run_streaming(
            &CommandSpec::new("python3")
                .arg("packaging/notices/release.py")
                .arg(action)
                .arg(std::path::absolute(dir)?.to_string_lossy())
                .arg(checkout.to_string_lossy())
                .arg(MODULE_FEATURES.join(","))
                .arg(&bun.version)
                .arg(&manifest.version)
                .cwd(&project.root),
        )?;
        Ok(())
    };
    notices("generate", &stage)?;
    let licenses = stage.join("licenses");
    std::fs::write(
        licenses.join("README.md"),
        licence_notice(&licenses, &bun.version, editor.is_some())?,
    )?;

    copy(&std::env::current_exe()?, &tools.join("lyracore"))?;
    for binary in [
        "lyracore",
        "lyracore-importer",
        "lyracore-delta-check",
        "spacetimedb-standalone",
        "spacetime",
    ] {
        runner
            .run_and_wait(&CommandSpec::new("strip").arg(tools.join(binary).to_string_lossy()))?;
    }
    write_executable(&stage.join(Release::LAUNCHER), LAUNCHER_SCRIPT)?;
    std::fs::write(
        stage.join(Release::MANIFEST),
        serde_json::to_string_pretty(&manifest)? + "\n",
    )?;

    let tarball = out.join(format!("{name}.tar.gz"));
    runner.run_and_wait(
        &CommandSpec::new("tar")
            .arg("-czf")
            .arg(tarball.to_string_lossy())
            .arg("-C")
            .arg(out.to_string_lossy())
            .arg(&name),
    )?;
    if editor.is_some() {
        let unpacked = tempfile::tempdir_in(&out)?;
        runner.run_and_wait(
            &CommandSpec::new("tar")
                .arg("-xzf")
                .arg(tarball.to_string_lossy())
                .arg("-C")
                .arg(unpacked.path().to_string_lossy())
                .arg(format!("{name}/licenses"))
                .arg(format!("{name}/share/datascripts/node_modules")),
        )?;
        notices("verify", &unpacked.path().join(&name))?;
    }
    std::fs::write(
        out.join(format!("{name}.tar.gz.sha256")),
        format!("{}  {name}.tar.gz\n", sha256(&tarball)?),
    )?;
    println!("Built {}", tarball.display());
    Ok(tarball)
}

fn host_platform(runner: &dyn ProcessRunner) -> Result<(String, String, Option<String>)> {
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    if !matches!(os, "linux" | "macos") || !matches!(arch, "x86_64" | "aarch64") {
        return Err(Error::Usage(format!(
            "`lyracore build` makes Releases for Linux and macOS on x86_64 or aarch64, not {os} \
             {arch}"
        )));
    }
    let glibc = if os == "linux" {
        let banner = runner
            .run_and_wait(&CommandSpec::new("getconf").arg("GNU_LIBC_VERSION"))
            .ok();
        let version = banner
            .as_deref()
            .and_then(|banner| banner.trim().strip_prefix("glibc "))
            .map(str::to_string)
            .ok_or_else(|| {
                Error::PrerequisiteMissing(
                    "`lyracore build` needs a glibc Linux; `getconf GNU_LIBC_VERSION` named none"
                        .into(),
                )
            })?;
        Some(version)
    } else {
        None
    };
    Ok((os.to_string(), arch.to_string(), glibc))
}

fn validate_version(version: &str) -> Result<()> {
    let valid = !version.is_empty()
        && version.len() <= 64
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
        && version.as_bytes()[0].is_ascii_alphanumeric();
    if valid {
        Ok(())
    } else {
        Err(Error::Usage(format!(
            "a Release version holds letters, digits, `.`, `-` and `+`, such as 0.1.0-alpha.1; \
             got '{version}'"
        )))
    }
}

/// The enabled Packages whose Rust `module/build.rs` compiles into the Module.
fn rust_packages(project: &ProjectLayout) -> Result<Vec<String>> {
    let mut names = Vec::new();
    let dir = project.packages_dir();
    if !dir.is_dir() {
        return Ok(names);
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.path().join("src/mod.rs").is_file() {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    names.sort();
    Ok(names)
}

fn bun_download(project: &ProjectLayout, platform: &str) -> Result<BunDownloads> {
    let path = project.root.join(BUN_DOWNLOADS);
    let downloads: BunDownloads =
        serde_json::from_slice(&std::fs::read(&path).map_err(|error| {
            Error::PrerequisiteMissing(format!("cannot read {}: {error}", path.display()))
        })?)?;
    let required = doctor::required_bun(project)?.to_string();
    if downloads.version != required {
        return Err(Error::PrerequisiteMissing(format!(
            "{} pins Bun {}, but datascripts/package.json requires {required}; update the pins",
            path.display(),
            downloads.version
        )));
    }
    if !downloads.assets.contains_key(platform) {
        return Err(Error::PrerequisiteMissing(format!(
            "{} pins no Bun for {platform}",
            path.display()
        )));
    }
    Ok(downloads)
}

fn target_dir(project: &ProjectLayout, runner: &dyn ProcessRunner) -> Result<PathBuf> {
    let metadata = runner.run_and_wait(
        &CommandSpec::new("cargo")
            .arg("metadata")
            .arg("--format-version")
            .arg("1")
            .arg("--no-deps")
            .arg("--locked")
            .cwd(&project.root),
    )?;
    let value: serde_json::Value = serde_json::from_str(&metadata)?;
    value["target_directory"]
        .as_str()
        .map(PathBuf::from)
        .ok_or_else(|| Error::Process("`cargo metadata` named no target directory".into()))
}

/// Download `url` to `path` unless a file with the pinned digest is already there.
fn fetch(runner: &dyn ProcessRunner, url: &str, path: &Path, digest: &str) -> Result<()> {
    if path.is_file() && sha256(path)? == digest {
        return Ok(());
    }
    let partial = path.with_extension("partial");
    runner.run_and_wait(
        &CommandSpec::new("curl")
            .arg("--fail")
            .arg("--location")
            .arg("--retry")
            .arg("3")
            .arg("--silent")
            .arg("--show-error")
            .arg("--output")
            .arg(partial.to_string_lossy())
            .arg(url),
    )?;
    let found = sha256(&partial)
        .map_err(|error| Error::Process(format!("downloading {url} left no file ({error})")))?;
    if found != digest {
        let _ = std::fs::remove_file(&partial);
        return Err(Error::Process(format!(
            "{url} has SHA-256 {found}, not the pinned {digest}; nothing was built from it"
        )));
    }
    std::fs::rename(&partial, path)?;
    Ok(())
}

fn sha256(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path)?;
    Ok(Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn copy(from: &Path, to: &Path) -> Result<()> {
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(from, to).map_err(|error| {
        Error::Process(format!(
            "cannot copy {} to {}: {error}",
            from.display(),
            to.display()
        ))
    })?;
    Ok(())
}

pub(crate) fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    if from.is_file() {
        return copy(from, to);
    }
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from).map_err(|error| {
        Error::Process(format!(
            "cannot copy {} to {}: {error}",
            from.display(),
            to.display()
        ))
    })? {
        let entry = entry?;
        if entry.file_name() == "node_modules" {
            continue;
        }
        copy_tree(&entry.path(), &to.join(entry.file_name()))?;
    }
    Ok(())
}

fn write_executable(path: &Path, text: &str) -> Result<()> {
    std::fs::write(path, text)?;
    make_executable(path)
}

fn make_executable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

fn licence_notice(licenses: &Path, bun_version: &str, has_editor: bool) -> Result<String> {
    use std::fmt::Write;

    let terms = std::fs::read_to_string(licenses.join("SpacetimeDB-LICENSE.txt"))?;
    let grant = terms
        .split_once("Additional Use Grant:")
        .and_then(|(_, rest)| rest.split_once("Change Date:"))
        .map(|(grant, _)| grant.trim_end())
        .filter(|grant| !grant.is_empty())
        .ok_or_else(|| Error::Process("missing SpacetimeDB Additional Use Grant".into()))?;
    let mut notice = format!(
        "# Release licences\n\n\
         LyraCore offers only its own programs, scripts and Module under MIT or Apache 2.0, \
         at your option. Third-party components retain their own terms.\n\n\
         **`libexec/spacetimedb-standalone` and `libexec/spacetime` are both modified \
         SpacetimeDB 2.14.0 by Clockwork Laboratories, Inc., under the Business Source License 1.1.** \
         See `licenses/SpacetimeDB-LICENSE.txt` for the full terms.\n\n\
         ```text\nAdditional Use Grant:{grant}\n```\n\n\
         `libexec/bun` is Bun {bun_version} (MIT), with statically linked components including \
         WebKit (LGPL 2.0) and TinyCC (LGPL 2.1). See `SOURCE-ACCESS.md`.\n"
    );
    if has_editor {
        notice
            .push_str("\n`libexec/meld` is Meld, with its own licences and third-party notices.\n");
    }
    notice.push_str("\n## Files in `licenses/`\n\n");
    let mut files = std::fs::read_dir(licenses)?
        .map(|entry| entry.map(|file| file.file_name()))
        .collect::<std::io::Result<Vec<_>>>()?;
    files.sort();
    for file in files {
        let file = file.to_string_lossy();
        let description = match file.as_ref() {
            "LICENSE-MIT" | "LICENSE-APACHE" => "LyraCore licence option",
            "SpacetimeDB-LICENSE.txt" => "Native Host and spacetime CLI",
            "Bun-LICENSE.md" => "Bun and embedded libraries",
            "Bun-Rust.txt" => "Bun runtime crates",
            "Apache-2.0-LLVM.txt" => "Wasmtime and Cranelift terms with the LLVM exception",
            "LGPL-2.0.txt" => "WebKit in Bun",
            "LGPL-2.1.txt" => "TinyCC in Bun",
            "MPL-2.0.txt" => "MPL crates in spacetime and Bun",
            "CDDL-1.0.txt" => "inferno in the Native Host",
            "Rust.txt" => "Rust standard library",
            "SQLite.txt" => "Importer database engine",
            "Meld-LICENSE" => "World Editor",
            "Meld-THIRD_PARTY_NOTICES.md" => "World Editor dependencies",
            "THIRD_PARTY_NOTICES.md" => "Rust programs and Module, by crate and version",
            "npm-NOTICES.md" => "Packages in share/datascripts/node_modules",
            "SOURCE-ACCESS.md" => "Source archives, modifications and rebuild instructions",
            name if name.starts_with("SpacetimeDB-npm-") => "Datascript SDK, see npm-NOTICES.md",
            _ => "Component licence and notices",
        };
        writeln!(notice, "- [`{file}`]({file}) — {description}").unwrap();
    }
    notice.push_str(
        "\nLyraCore is not affiliated with, endorsed by or sponsored by Blizzard Entertainment, Inc. \
         World of Warcraft is a trademark of Blizzard Entertainment, Inc. LyraCore ships no game \
         client and no game files: you need your own 1.12.1 client.\n",
    );
    Ok(notice)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proc::fake::{Call, FakeStack, FAKE_RUST_VERSION};
    use tempfile::TempDir;

    const DISCLAIMER: &str = "\n\nLyraCore is not affiliated with, endorsed by or sponsored by Blizzard Entertainment, Inc. World of Warcraft is a trademark of Blizzard Entertainment, Inc. LyraCore ships no game client and no game files: you need your own 1.12.1 client.\n";

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn platform() -> String {
        format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
    }

    /// A checkout whose build outputs already exist, so the fake runner's builds "produce" them.
    fn checkout(tmp: &TempDir) -> ProjectLayout {
        let root = tmp.path();
        write(&root.join("Cargo.toml"), "[workspace]\n");
        write(
            &root.join("native-host/rust-toolchain.toml"),
            &format!("[toolchain]\nchannel = \"{FAKE_RUST_VERSION}\"\n"),
        );
        write(&root.join("native-host/prepare-host.py"), "");
        write(
            &root.join("datascripts/package.json"),
            r#"{"engines":{"bun":"1.4.3"}}"#,
        );
        for file in [
            "bun.lock",
            "tsconfig.json",
            "lib/index.ts",
            "runtime-scripts/build-scripts.ts",
            "src/reference.ts",
        ] {
            write(&root.join("datascripts").join(file), "{}");
        }
        write(&root.join("datascripts/node_modules/left-out.js"), "");
        write(&root.join("datascripts/tests/left-out.test.ts"), "");
        let bun_zip = b"bun archive";
        let licence = b"Bun itself is MIT-licensed.";
        write(
            &root.join(BUN_DOWNLOADS),
            &serde_json::json!({
                "version": "1.4.3",
                "license_sha256": hex(licence),
                "assets": { platform(): { "name": "bun-test", "sha256": hex(bun_zip) } },
            })
            .to_string(),
        );
        let downloads = root.join(".lyracore/downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        std::fs::write(downloads.join("bun-test-1.4.3.zip"), bun_zip).unwrap();
        std::fs::write(downloads.join("bun-1.4.3-LICENSE.md"), licence).unwrap();
        write(&downloads.join("bun-1.4.3/bun-test/bun"), "bun");
        for file in [
            "pull-vmangos.py",
            "vmangos.lock",
            "import-manifest.sh",
            "import-class-spells.sh",
            "vmangos-source.sh",
        ] {
            write(&root.join("importer/scripts").join(file), file);
        }
        write(
            &root.join("docs/package-api.md"),
            "# Package API, version 5\n",
        );
        for file in ["LICENSE-MIT", "LICENSE-APACHE"] {
            write(&root.join(file), file);
        }
        write(
            &root.join("target/wasm32-unknown-unknown/release/lyracore_module.wasm"),
            "wasm",
        );
        for binary in ["lyracore-importer", "lyracore-delta-check"] {
            write(&root.join("target/release").join(binary), binary);
        }
        let host = root.join(".lyracore/native-host/SpacetimeDB");
        for binary in ["spacetimedb-standalone", "spacetimedb-cli"] {
            write(&host.join("target/release").join(binary), binary);
        }
        write(&host.join("LICENSE.txt"), "Business Source License 1.1\nAdditional Use Grant: exact\n  wording\n\nChange Date: later");
        write(
            &host.join(HOST_LOG_SOURCE),
            &format!("{HOST_DISK_WRITER}\n{HOST_CONSOLE_WRITER}\n"),
        );
        write(&host.join(HOST_STOP_SOURCE), HOST_STOP_LINE);

        write(
            &host.join(SCHEMA_EXTRACT_SOURCE),
            &format!(
                "// Reads to EOF, keeping at most\nasync fn read_bounded(\n{SCHEMA_READ_LIMIT}\n\
                 /// The inspector's stderr as an error message suffix\n\
                 /// Inspect exactly the artifact bytes\n{SCHEMA_FAILURE}\n"
            ),
        );
        for version in ["0.1.0-alpha.1", "custom-01234567"] {
            write(
                &root.join(format!(
                    "target/lyracore-release/lyracore-{version}-{}.tar.gz",
                    platform()
                )),
                "the archive tar writes",
            );
        }
        write(&root.join("packages/README.md"), "");
        write(&root.join("packages/bots/src/mod.rs"), "");
        write(&root.join("packages/quests/data/x.json"), "");
        ProjectLayout::from_root(root).unwrap()
    }

    fn hex(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn stack(project: &ProjectLayout) -> FakeStack {
        FakeStack::new()
            .with_stdout("git rev-parse HEAD", &format!("{COMMIT}\n"))
            .with_stdout("getconf GNU_LIBC_VERSION", "glibc 2.35\n")
            .with_stdout(
                "cargo metadata",
                &serde_json::json!({ "target_directory": project.root.join("target") }).to_string(),
            )
    }

    fn build(project: &ProjectLayout, stack: &FakeStack) -> Result<PathBuf> {
        run(
            project,
            &stack.runner(),
            &BuildOptions {
                version: Some("0.1.0-alpha.1".into()),
                ..BuildOptions::default()
            },
        )
    }

    #[test]
    fn release_build_reads_the_commit_from_the_verified_packages_checkout() {
        let tmp = TempDir::new().unwrap();
        let checkout = Path::new("official-packages");
        let dir = tmp.path().join(checkout);
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        let stack =
            FakeStack::new().with_stdout("git rev-parse --verify HEAD", &format!("{COMMIT}\n"));

        let commit = official_packages_commit(tmp.path(), &stack.runner(), checkout).unwrap();

        assert_eq!(commit, COMMIT);
        assert!(matches!(
            stack.calls().as_slice(),
            [Call::Wait(spec)] if spec.cwd_value() == Some(dir.as_path())
        ));
    }

    #[test]
    fn a_build_lays_out_a_release_with_its_manifest_and_archive() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let stack = stack(&project);

        let tarball = build(&project, &stack).unwrap();

        let checkout = project.host_checkout();
        let source = checkout.join(SCHEMA_EXTRACT_SOURCE);
        let patched = std::fs::read_to_string(&source).unwrap();
        assert!(patched.contains("lyracore_diagnostics::failure(status"));
        assert!(!patched.contains("inspector_diagnostics(&diagnostics)"));
        patch_schema_diagnostics(&checkout).unwrap();
        assert_eq!(std::fs::read_to_string(source).unwrap(), patched);

        let source = checkout.join(HOST_LOG_SOURCE);
        let host_log = std::fs::read_to_string(&source).unwrap();
        assert!(host_log.contains(".rotation(rolling::Rotation::DAILY)"));
        assert!(host_log.contains(".max_log_files(7)"));
        let stop = std::fs::read_to_string(checkout.join(HOST_STOP_SOURCE)).unwrap();
        assert!(stop.contains("writeln!(std::io::stdout().lock()"));
        patch_release_host_logs(&checkout).unwrap();
        assert_eq!(std::fs::read_to_string(source).unwrap(), host_log);

        let name = format!("lyracore-0.1.0-alpha.1-{}", platform());
        let out = project.root.join("target/lyracore-release");
        assert_eq!(tarball, out.join(format!("{name}.tar.gz")));
        let release = Release::load(&out.join(&name)).unwrap();
        assert_eq!(release.manifest.version, "0.1.0-alpha.1");
        assert_eq!(release.manifest.core_commit, COMMIT);
        assert_eq!(release.manifest.platform(), platform());
        if cfg!(target_os = "linux") {
            assert_eq!(release.manifest.glibc.as_deref(), Some("2.35"));
        }
        assert_eq!(release.manifest.module_features, ["debug_reducers"]);
        assert_eq!(release.manifest.packages, ["bots"]);
        for file in [
            "bin/lyracore",
            "libexec/lyracore",
            "libexec/spacetimedb-standalone",
            "libexec/spacetime",
            "libexec/lyracore-importer",
            "libexec/lyracore-delta-check",
            "libexec/bun",
            "share/docs/package-api.md",
            "share/module.wasm",
            "share/importer/pull-vmangos.py",
            "share/importer/vmangos.lock",
            "share/importer/import-manifest.sh",
            "share/importer/import-class-spells.sh",
            "share/importer/vmangos-source.sh",
            "share/datascripts/lib/index.ts",
            "share/datascripts/runtime-scripts/build-scripts.ts",
            "licenses/SpacetimeDB-LICENSE.txt",
            "licenses/Bun-LICENSE.md",
            "licenses/LICENSE-MIT",
            "licenses/LICENSE-APACHE",
            "licenses/README.md",
        ] {
            assert!(release.dir.join(file).is_file(), "{file} is missing");
        }
        for (_, file) in EDITOR_FILES {
            assert!(!release.dir.join(file).exists(), "{file} was included");
        }
        let notice = std::fs::read_to_string(release.dir.join("licenses/README.md")).unwrap();
        assert!(notice.ends_with(DISCLAIMER));
        assert!(!notice.contains(Release::EDITOR));
        assert!(notice.contains("Additional Use Grant: exact\n  wording\n```"));
        assert!(notice.contains("both modified SpacetimeDB 2.14.0"));
        for file in [
            "Bun-LICENSE.md",
            "LICENSE-APACHE",
            "LICENSE-MIT",
            "SpacetimeDB-LICENSE.txt",
        ] {
            assert!(notice.contains(&format!("]({file})")));
        }
        assert!(stack
            .rendered()
            .iter()
            .any(|cmd| cmd.contains("packaging/notices/release.py generate")
                && cmd.ends_with("debug_reducers 1.4.3 0.1.0-alpha.1")));
        assert!(!release
            .dir
            .join("share/datascripts/node_modules/left-out.js")
            .exists());
        assert!(!release.dir.join("share/datascripts/tests").exists());
        assert_eq!(
            std::fs::read_to_string(release.dir.join("libexec/spacetime")).unwrap(),
            "spacetimedb-cli"
        );
        let rendered = stack.rendered();
        assert!(rendered
            .iter()
            .any(|call| call.ends_with(&format!("-C {} {name}", out.display()))));
        let checksum = std::fs::read_to_string(out.join(format!("{name}.tar.gz.sha256"))).unwrap();
        assert!(
            checksum.ends_with(&format!("  {name}.tar.gz\n")),
            "{checksum}"
        );
    }

    #[test]
    fn the_release_archive_includes_the_supplied_meld_binary_and_licences() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let editor = project.root.join("editor-artifact");
        for (file, _) in EDITOR_FILES {
            write(&editor.join(file), file);
        }
        let stack = stack(&project);
        let tarball = run(
            &project,
            &stack.runner(),
            &BuildOptions {
                version: Some("0.1.0-alpha.1".into()),
                editor: Some("editor-artifact".into()),
                ..BuildOptions::default()
            },
        )
        .unwrap();

        let name = format!("lyracore-0.1.0-alpha.1-{}", platform());
        let release = Release::load(&tarball.parent().unwrap().join(&name)).unwrap();
        for (contents, path) in EDITOR_FILES {
            assert_eq!(
                std::fs::read_to_string(release.dir.join(path)).unwrap(),
                contents
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(release.dir.join(Release::EDITOR))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o755);
        }
        let notice = std::fs::read_to_string(release.dir.join("licenses/README.md")).unwrap();
        assert!(notice.ends_with(DISCLAIMER));
        for text in [
            Release::EDITOR,
            "Meld-LICENSE",
            "Meld-THIRD_PARTY_NOTICES.md",
        ] {
            assert!(notice.contains(text), "{text} is missing from the notice");
        }
        let commands = stack.rendered();
        let unpack = commands
            .iter()
            .position(|cmd| cmd.starts_with("tar -xzf "))
            .unwrap();
        assert!(commands[unpack].ends_with(&format!(
            "{name}/licenses {name}/share/datascripts/node_modules"
        )));
        assert!(commands[unpack + 1].contains("packaging/notices/release.py verify"));
        assert!(stack
            .rendered()
            .iter()
            .any(|cmd| cmd.starts_with("tar -czf ") && cmd.ends_with(&name)));
    }

    #[test]
    fn a_missing_editor_artifact_file_is_refused_before_building() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let editor = project.root.join("editor-artifact");
        let stack = stack(&project);
        for (file, _) in EDITOR_FILES {
            let error = run(
                &project,
                &stack.runner(),
                &BuildOptions {
                    editor: Some("editor-artifact".into()),
                    ..BuildOptions::default()
                },
            )
            .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains(&format!("editor-artifact/{file}")),
                "{error}"
            );
            write(&editor.join(file), file);
        }
        assert!(stack.calls().is_empty());
    }

    #[test]
    fn the_module_is_built_with_debug_reducers_and_no_test_fixture() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let stack = stack(&project);
        build(&project, &stack).unwrap();
        let rendered = stack.rendered();
        let module = rendered
            .iter()
            .find(|call| call.contains("-p lyracore-module"))
            .expect("the Module is built");
        assert!(module.ends_with("--features=debug_reducers"), "{module}");
        assert!(
            rendered.iter().all(|call| !call.contains("fixture")),
            "{rendered:?}"
        );
        let publish_typings = rendered
            .iter()
            .find(|call| call.contains("generate --lang typescript"))
            .unwrap();
        assert!(publish_typings.contains("--bin-path"), "{publish_typings}");
        assert!(rendered
            .iter()
            .all(|call| !call.contains("spacetime publish")));
    }

    #[test]
    fn a_cached_download_with_its_pinned_digest_is_not_fetched_again() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let stack = stack(&project);
        build(&project, &stack).unwrap();
        assert!(stack
            .rendered()
            .iter()
            .all(|call| !call.starts_with("curl")));
    }

    #[test]
    fn a_download_with_another_digest_builds_nothing_from_it() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        std::fs::write(
            project.root.join(".lyracore/downloads/bun-test-1.4.3.zip"),
            b"tampered",
        )
        .unwrap();
        let stack = stack(&project);
        let partial = project
            .root
            .join(".lyracore/downloads/bun-test-1.4.3.partial");
        std::fs::write(&partial, b"tampered").unwrap();

        let error = build(&project, &stack).unwrap_err();

        assert!(error.to_string().contains("not the pinned"), "{error}");
        assert!(!partial.exists());
        assert!(!stack.calls().iter().any(|call| matches!(
            call,
            Call::Wait(spec) if spec.program() == "tar"
        )));
    }

    #[test]
    fn a_version_that_is_not_a_plain_name_is_refused_before_anything_builds() {
        for version in ["", "../x", "0.1 alpha", "-rc"] {
            let tmp = TempDir::new().unwrap();
            let project = checkout(&tmp);
            let stack = stack(&project);
            let error = run(
                &project,
                &stack.runner(),
                &BuildOptions {
                    version: Some(version.into()),
                    ..BuildOptions::default()
                },
            )
            .unwrap_err();
            assert!(error.to_string().contains("Release version"), "{error}");
            assert!(stack
                .rendered()
                .iter()
                .all(|call| !call.starts_with("cargo build")));
        }
    }

    #[test]
    fn a_custom_release_is_named_after_its_commit_by_default() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let stack = stack(&project);
        let tarball = run(&project, &stack.runner(), &BuildOptions::default()).unwrap();
        assert!(tarball
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("lyracore-custom-01234567-"));
    }

    #[test]
    fn a_bun_pin_that_disagrees_with_the_datascript_toolchain_is_refused() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        write(
            &project.root.join("datascripts/package.json"),
            r#"{"engines":{"bun":"1.5.0"}}"#,
        );
        let stack = stack(&project);
        let error = build(&project, &stack).unwrap_err();
        assert!(error.to_string().contains("update the pins"), "{error}");
        assert!(stack
            .rendered()
            .iter()
            .all(|call| !call.starts_with("cargo build")));
    }
}
