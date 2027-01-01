//! A Release: the prebuilt LyraCore that a project folder runs. Layout and manifest:
//! docs/commands.md#releases.
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The one Module feature set CI tests, so the only one a Release carries.
pub const MODULE_FEATURES: [&str; 1] = ["debug_reducers"];

/// What `release.json` records about a Release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub version: String,
    pub core_commit: String,
    pub os: String,
    pub arch: String,
    /// The glibc of the machine that built it, which is the oldest glibc it runs on. `None` on
    /// macOS.
    pub glibc: Option<String>,
    pub module_features: Vec<String>,
    /// The Official Package Collection revision verified for this Release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub official_packages_commit: Option<String>,
    /// The SHA-256 of the rules library. A Release before 0.2 has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules_sha256: Option<String>,
    /// The Packages whose Rust is compiled into the Module. Empty for an Official Release.
    pub packages: Vec<String>,
}

/// A Release version that has an order: `MAJOR.MINOR.PATCH` with an optional `-suffix`, compared as
/// Semantic Versioning does. A Custom Release can have a version without one.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    numbers: [u64; 3],
    /// A version with a suffix comes before the same version without it.
    full: bool,
    suffix: Vec<Identifier>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Identifier {
    Number(u64),
    Text(String),
}

impl Version {
    pub fn parse(version: &str) -> Option<Self> {
        let version = version.split('+').next()?;
        let (numbers, suffix) = match version.split_once('-') {
            Some((numbers, suffix)) => (numbers, Some(suffix)),
            None => (version, None),
        };
        let numbers = numbers
            .split('.')
            .map(|number| number.parse().ok())
            .collect::<Option<Vec<u64>>>()?;
        Some(Self {
            numbers: numbers.try_into().ok()?,
            full: suffix.is_none(),
            suffix: suffix
                .into_iter()
                .flat_map(|suffix| suffix.split('.'))
                .map(|part| match part.parse() {
                    Ok(number) => Identifier::Number(number),
                    Err(_) => Identifier::Text(part.to_owned()),
                })
                .collect(),
        })
    }

    /// The Release Line, such as 0.1.
    pub fn line(&self) -> String {
        format!("{}.{}", self.numbers[0], self.numbers[1])
    }

    pub(crate) fn is_next_line_after(&self, earlier: &Self) -> bool {
        self.numbers[0] == earlier.numbers[0]
            && earlier.numbers[1].checked_add(1) == Some(self.numbers[1])
    }

    /// Whether this Release takes over the database of a Realm that `earlier` runs, although its line
    /// has other rules. An older Realm goes to the last 0.1 release first, which repairs its rows.
    pub(crate) fn converts(&self, earlier: &Self) -> bool {
        self.line() == "0.2"
            && earlier.line() == "0.1"
            && Some(earlier) >= Self::parse(Self::FIRST_CONVERTED).as_ref()
    }

    pub(crate) const FIRST_CONVERTED: &str = "0.1.2";

    pub fn is_full(&self) -> bool {
        self.full
    }

    /// A prerelease of a line's first release. No later release takes over its Realm. From 0.2 on, a
    /// release candidate is part of its line, because a tester can move a Realm to it.
    pub fn is_before_its_line(&self) -> bool {
        let candidate = self.suffix.first() == Some(&Identifier::Text("rc".into()));
        self.numbers[2] == 0 && !self.full && !(candidate && self.numbers >= [0, 2, 0])
    }
}

pub(crate) fn is_git_commit(commit: &str) -> bool {
    commit.len() == 40 && commit.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The Source Checkout launcher installs the CLI under .lyracore/cli/<commit>/bin.
pub fn version_line(release: Option<&Release>) -> String {
    if let Some(release) = release {
        return format!(
            "LyraCore {} ({})",
            release.manifest.version, release.manifest.core_commit
        );
    }
    let version = env!("CARGO_PKG_VERSION");
    let commit = std::env::current_exe()
        .ok()
        .and_then(|exe| {
            let dir = exe.parent()?.parent()?;
            if !dir.parent()?.ends_with(".lyracore/cli") {
                return None;
            }
            Some(dir.file_name()?.to_str()?.to_owned())
        })
        .or_else(|| {
            let project = crate::project::ProjectLayout::discover().ok()?;
            crate::cmd::update::read_pin(&project)
        });
    match commit.filter(|commit| is_git_commit(commit)) {
        Some(commit) => format!("lyracore-cli {version} ({commit})"),
        None => format!("lyracore-cli {version}"),
    }
}

impl Manifest {
    pub fn platform(&self) -> String {
        format!("{}-{}", self.os, self.arch)
    }

    pub fn archive_name(&self) -> String {
        format!("lyracore-{}-{}", self.version, self.platform())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub dir: PathBuf,
    pub manifest: Manifest,
}

impl Release {
    pub const MANIFEST: &'static str = "release.json";
    pub const TOOLS_DIR: &'static str = "libexec";
    pub const LAUNCHER: &'static str = "bin/lyracore";
    pub const EDITOR: &'static str = "libexec/meld";

    pub fn load(dir: &Path) -> Result<Self> {
        let path = dir.join(Self::MANIFEST);
        let text = std::fs::read_to_string(&path).map_err(|error| {
            Error::ProjectLayout(format!("cannot read {}: {error}", path.display()))
        })?;
        let manifest = serde_json::from_str(&text).map_err(|error| {
            Error::ProjectLayout(format!(
                "{} is not a LyraCore Release manifest: {error}",
                path.display()
            ))
        })?;
        Ok(Self {
            dir: dir.to_path_buf(),
            manifest,
        })
    }

    /// The Release whose `libexec/lyracore` is running, or `None` for a CLI a Source Checkout
    /// installed from its pin.
    pub fn current() -> Result<Option<Self>> {
        let exe = std::env::current_exe()?.canonicalize()?;
        let Some(dir) = exe
            .parent()
            .filter(|tools| tools.ends_with(Self::TOOLS_DIR))
            .and_then(Path::parent)
        else {
            return Ok(None);
        };
        if !dir.join(Self::MANIFEST).is_file() {
            return Ok(None);
        }
        Self::load(dir).map(Some)
    }

    /// The installed Releases: the folders beside this one, and this one.
    pub fn installed(&self) -> Vec<Self> {
        self.dir
            .parent()
            .and_then(|releases| std::fs::read_dir(releases).ok())
            .into_iter()
            .flatten()
            .filter_map(|entry| Self::load(&entry.ok()?.path()).ok())
            .filter(|release| release.dir.join(Self::LAUNCHER).is_file())
            .collect()
    }

    /// The installed Release that `version` and `core_commit` name.
    pub fn installed_beside(&self, version: &str, core_commit: &str) -> Option<Self> {
        self.installed().into_iter().find(|release| {
            release.manifest.version == version && release.manifest.core_commit == core_commit
        })
    }

    pub fn tools_dir(&self) -> PathBuf {
        self.dir.join(Self::TOOLS_DIR)
    }

    pub fn host_bin(&self) -> PathBuf {
        self.tools_dir().join("spacetimedb-standalone")
    }

    pub fn importer_bin(&self) -> PathBuf {
        self.tools_dir().join("lyracore-importer")
    }

    pub fn delta_check_bin(&self) -> PathBuf {
        self.tools_dir().join("lyracore-delta-check")
    }

    /// The Module as a native library.
    pub fn rules(&self) -> PathBuf {
        self.dir.join("share").join(crate::rules::file_name())
    }

    /// Reads the rules, and refuses any that `lyracore build` did not put here. Returns their SHA-256.
    pub fn check_rules(&self) -> Result<String> {
        let rules = self.rules();
        let problem = match crate::rules::file_digest(&rules) {
            Ok(found) if Some(&found) == self.manifest.rules_sha256.as_ref() => return Ok(found),
            Ok(_) => format!("{} is not the file that it was built with", rules.display()),
            Err(error) => format!("cannot read {}: {error}", rules.display()),
        };
        Err(Error::ProjectLayout(format!(
            "LyraCore {} is damaged: {problem}. Delete {} and install this version again.",
            self.manifest.version,
            self.dir.display()
        )))
    }

    pub fn importer_scripts_dir(&self) -> PathBuf {
        self.dir.join("share/importer")
    }

    pub fn datascripts_dir(&self) -> PathBuf {
        self.dir.join("share/datascripts")
    }

    /// Prepend the private tools to `PATH`, so `spacetime` and `bun` are the Release's own.
    pub fn put_tools_first_on_path(&self) {
        let mut paths = vec![self.tools_dir()];
        if let Some(path) = std::env::var_os("PATH") {
            paths.extend(std::env::split_paths(&path));
        }
        if let Ok(joined) = std::env::join_paths(paths) {
            std::env::set_var("PATH", joined);
        }
    }

    /// Whether this Release's Module carries the Rust of the Package `name`.
    pub fn compiles_in(&self, name: &str) -> bool {
        self.manifest.packages.iter().any(|package| package == name)
    }
}

/// `bin/lyracore`: refuses a machine the Release was not built for before any binary loads, so the
/// user reads a sentence instead of a loader error.
pub const LAUNCHER_SCRIPT: &str = r#"#!/bin/sh
set -eu
# Follow links by hand: macOS before 12.3 has no `readlink -f`.
self=$0
while [ -L "$self" ]; do
    link=$(readlink -- "$self")
    case $link in
        /*) self=$link ;;
        *) self=$(dirname -- "$self")/$link ;;
    esac
done
release=$(CDPATH= cd -- "$(dirname -- "$self")/.." && pwd -P)
manifest=$release/release.json
if [ ! -f "$manifest" ]; then
    printf 'lyracore: %s has no release.json; this launcher runs only inside a Release.\n' "$release" >&2
    exit 1
fi
field() {
    sed -n "s/^  \"$1\": \"\(.*\)\",\{0,1\}$/\1/p" "$manifest"
}
version=$(field version)
os=$(field os)
arch=$(field arch)
glibc=$(field glibc)
case $(uname -s) in
    Linux) host_os=linux ;;
    Darwin) host_os=macos ;;
    *) host_os=$(uname -s) ;;
esac
case $(uname -m) in
    x86_64 | amd64) host_arch=x86_64 ;;
    arm64 | aarch64) host_arch=aarch64 ;;
    *) host_arch=$(uname -m) ;;
esac
refuse() {
    printf 'lyracore: LyraCore %s is built for %s %s%s, but %s.\n' \
        "$version" "$os" "$arch" "${glibc:+ with glibc $glibc or newer}" "$1" >&2
    printf 'lyracore: download the Release for this machine, or run `lyracore build --version 0.2.0+myname` in a Source Checkout.\n' >&2
    exit 1
}
if [ "$os" != "$host_os" ] || [ "$arch" != "$host_arch" ]; then
    refuse "this machine is $host_os $host_arch"
fi
if [ -n "$glibc" ]; then
    have=$(getconf GNU_LIBC_VERSION 2>/dev/null | sed -n 's/^glibc //p')
    [ -n "$have" ] || refuse "this machine has no glibc"
    have_major=${have%%.*}
    have_minor=${have#*.}
    have_minor=${have_minor%%.*}
    need_major=${glibc%%.*}
    need_minor=${glibc#*.}
    need_minor=${need_minor%%.*}
    if [ "$have_major" -lt "$need_major" ] ||
        { [ "$have_major" -eq "$need_major" ] && [ "$have_minor" -lt "$need_minor" ]; }; then
        refuse "this machine has glibc $have"
    fi
fi
exec "$release/libexec/lyracore" "$@"
"#;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tempfile::TempDir;

    /// The rules of a test Release hold only its version.
    fn rules_sha256(version: &str) -> Option<String> {
        use sha2::{Digest, Sha256};
        Some(format!("{:x}", Sha256::digest(version)))
    }

    pub(crate) fn manifest() -> Manifest {
        Manifest {
            version: "0.1.0-alpha.1".into(),
            rules_sha256: rules_sha256("0.1.0-alpha.1"),
            core_commit: "0123456789abcdef0123456789abcdef01234567".into(),
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            glibc: None,
            module_features: vec!["debug_reducers".into()],
            official_packages_commit: None,
            packages: vec![],
        }
    }

    pub(crate) fn release(dir: &Path, manifest: &Manifest) -> Release {
        for folder in [Release::TOOLS_DIR, "share"] {
            std::fs::create_dir_all(dir.join(folder)).unwrap();
        }
        std::fs::write(
            dir.join("share").join(crate::rules::file_name()),
            &manifest.version,
        )
        .unwrap();
        let manifest = Manifest {
            rules_sha256: rules_sha256(&manifest.version),
            ..manifest.clone()
        };
        std::fs::write(
            dir.join(Release::MANIFEST),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        Release::load(dir).unwrap()
    }

    #[test]
    fn a_release_knows_the_rules_that_it_was_built_with() {
        let tmp = TempDir::new().unwrap();
        let mut release = release(tmp.path(), &manifest());
        assert_eq!(
            Some(release.check_rules().unwrap()),
            release.manifest.rules_sha256
        );
        let refused = |release: &Release, why: &str| {
            let error = release.check_rules().unwrap_err().to_string();
            assert!(error.contains(why), "{error}");
            assert!(error.contains("install this version again"), "{error}");
        };
        std::fs::write(release.rules(), "other rules").unwrap();
        refused(&release, "is not the file that it was built with");
        std::fs::remove_file(release.rules()).unwrap();
        refused(&release, "cannot read");
        std::fs::write(release.rules(), &release.manifest.version).unwrap();
        release.manifest.rules_sha256 = None;
        refused(&release, "is not the file that it was built with");
    }

    #[test]
    fn a_manifest_round_trips_through_release_json() {
        let tmp = TempDir::new().unwrap();
        let loaded = release(tmp.path(), &manifest());
        assert_eq!(loaded.manifest, manifest());
        assert_eq!(
            loaded.manifest.archive_name(),
            format!(
                "lyracore-0.1.0-alpha.1-{}-{}",
                std::env::consts::OS,
                std::env::consts::ARCH
            )
        );
    }

    #[test]
    fn versions_sort_as_semantic_versions_and_name_their_line() {
        let sorted = [
            "0.1.0-alpha.1",
            "0.1.0-alpha.2",
            "0.1.0-alpha.10",
            "0.1.0-rc.1",
            "0.1.0",
            "0.1.1-pr.7",
            "0.1.1",
            "0.1.10",
            "0.2.0",
        ]
        .map(|version| Version::parse(version).unwrap());
        assert!(sorted.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(sorted[7].line(), "0.1");
        assert_eq!(sorted[8].line(), "0.2");
        assert!(sorted[3].is_before_its_line());
        assert!(!sorted[4].is_before_its_line());
        assert!(!sorted[5].is_before_its_line());
        for (version, before) in [("0.2.0-rc.1", false), ("0.2.0-dev.1", true)] {
            assert_eq!(
                Version::parse(version).unwrap().is_before_its_line(),
                before
            );
        }
        assert_eq!(Version::parse("0.1.1+build"), Version::parse("0.1.1"));
        for version in ["custom-01234567", "0.1", "0.1.x", ""] {
            assert_eq!(Version::parse(version), None, "{version}");
        }
    }

    #[test]
    fn an_installed_release_is_found_by_version_and_commit() {
        let tmp = TempDir::new().unwrap();
        let old = manifest();
        let new = Manifest {
            version: "0.1.1".into(),
            ..manifest()
        };
        install_launcher(&tmp.path().join("old"), &old);
        let new = release(&tmp.path().join("new"), &new);
        std::fs::create_dir(tmp.path().join("not-a-release")).unwrap();

        let found = new.installed_beside(&old.version, &old.core_commit);
        assert_eq!(found.unwrap().dir, tmp.path().join("old"));
        assert_eq!(new.installed_beside(&old.version, &"f".repeat(40)), None);
        // This one has no launcher, so it is not a complete Release.
        assert_eq!(new.installed_beside("0.1.1", &old.core_commit), None);
    }

    #[test]
    fn a_folder_without_a_manifest_is_not_a_release() {
        let tmp = TempDir::new().unwrap();
        let error = Release::load(tmp.path()).unwrap_err();
        assert!(error.to_string().contains("release.json"), "{error}");
    }

    fn launch(manifest: &Manifest) -> std::process::Output {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("lyracore");
        install_launcher(&dir, manifest);
        std::process::Command::new("sh")
            .arg(dir.join(Release::LAUNCHER))
            .arg("start")
            .output()
            .unwrap()
    }

    pub(crate) fn install_launcher(dir: &Path, manifest: &Manifest) {
        release(dir, manifest);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(dir.join(Release::LAUNCHER), LAUNCHER_SCRIPT).unwrap();
        std::fs::write(
            dir.join("libexec/lyracore"),
            "#!/bin/sh\nprintf 'ran %s\\n' \"$*\"\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                dir.join("libexec/lyracore"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_launcher_finds_its_release_through_a_chain_of_relative_links() {
        let tmp = TempDir::new().unwrap();
        install_launcher(&tmp.path().join("releases/r1"), &manifest());
        let bin = tmp.path().join("home/.local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::os::unix::fs::symlink("../../../releases/r1/bin/lyracore", bin.join("current"))
            .unwrap();
        std::os::unix::fs::symlink("current", bin.join("lyracore")).unwrap();
        let output = std::process::Command::new("sh")
            .arg(bin.join("lyracore"))
            .arg("status")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "ran status\n");
    }

    #[test]
    fn the_launcher_outside_a_release_says_so() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("lyracore"), LAUNCHER_SCRIPT).unwrap();
        let output = std::process::Command::new("sh")
            .arg(tmp.path().join("lyracore"))
            .output()
            .unwrap();
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("has no release.json"), "{stderr}");
    }

    #[test]
    fn the_launcher_runs_the_cli_on_the_machine_the_release_was_built_for() {
        let output = launch(&manifest());
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "ran start\n");
    }

    #[test]
    fn the_launcher_refuses_another_platform_in_a_sentence() {
        let output = launch(&Manifest {
            os: "plan9".into(),
            ..manifest()
        });
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("LyraCore 0.1.0-alpha.1 is built for plan9"),
            "{stderr}"
        );
        assert!(stderr.contains("download the Release for this machine"));
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn the_launcher_refuses_an_older_glibc_and_accepts_a_newer_one() {
        let newer = launch(&Manifest {
            glibc: Some("2.17".into()),
            ..manifest()
        });
        assert!(newer.status.success(), "{newer:?}");
        let older = launch(&Manifest {
            glibc: Some("2.999".into()),
            ..manifest()
        });
        assert!(!older.status.success());
        let stderr = String::from_utf8_lossy(&older.stderr);
        assert!(
            stderr.contains("with glibc 2.999 or newer, but this machine has glibc 2."),
            "{stderr}"
        );
    }
}
