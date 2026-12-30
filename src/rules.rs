//! The native rules library: how a checkout builds it, how it gets to the Host, and how its schema
//! is read. The Host's side is in native-host/tests/life.md of LyraCore.
use crate::cmd::preflight::module_command;
use crate::http::HttpClient;
use crate::proc::{CommandSpec, ProcessRunner};
use crate::project::ProjectLayout;
use crate::{Error, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::env::consts;
use std::fs::{self, File};
use std::path::{Path, PathBuf};

/// `rules.so` or `rules.dylib`, the name that the Host looks for.
pub fn file_name() -> String {
    format!("rules.{}", consts::DLL_EXTENSION)
}

/// The target that the Host demands in a receipt.
fn platform() -> String {
    let system = if cfg!(target_os = "macos") {
        "apple-darwin"
    } else {
        "unknown-linux-gnu"
    };
    format!("{}-{system}", consts::ARCH)
}

pub(crate) fn build_command(project: &ProjectLayout) -> CommandSpec {
    module_command(project, "cargo")
        .arg("build")
        .arg("--locked")
        .arg("--release")
        .arg("--lib")
        .arg("-p")
        .arg(ProjectLayout::MODULE_PACKAGE)
        .arg(ProjectLayout::DEPLOY_FEATURES)
}

/// Builds the rules of a checkout as a Realm runs them.
pub(crate) fn build(project: &ProjectLayout, runner: &dyn ProcessRunner) -> Result<PathBuf> {
    runner.run_streaming(&build_command(project))?;
    Ok(project.target_dir(runner)?.join("release").join(format!(
        "{}lyracore_module.{}",
        consts::DLL_PREFIX,
        consts::DLL_EXTENSION
    )))
}

/// Puts the rules of this project where its Host finds them. The digest names them in a publish.
pub(crate) fn prepare(project: &ProjectLayout, runner: &dyn ProcessRunner) -> Result<String> {
    match project.release() {
        Some(release) => stage(project, &release.rules(), &release.manifest.version, None),
        None => stage(project, &build(project, runner)?, "source", None),
    }
}

/// Copies a library into a folder that its digest names. The Host never sees a half-written one, and
/// a folder that exists stays as it is.
pub(crate) fn stage(
    project: &ProjectLayout,
    library: &Path,
    version: &str,
    build: Option<&Value>,
) -> Result<String> {
    let root = project.rules_dir();
    crate::project::create_private_dir(&root)?;
    #[cfg(unix)]
    crate::project::restrict_state_dir(&root)?;
    let dir = tempfile::Builder::new()
        .prefix(".stage-")
        .tempdir_in(&root)?;
    #[cfg(unix)]
    crate::project::restrict_state_dir(dir.path())?;
    if let Some(build) = build {
        fs::write(
            dir.path().join("build.json"),
            serde_json::to_vec_pretty(build)?,
        )?;
    }
    let target = dir.path().join(file_name());
    // A filesystem that can share blocks between files does so here.
    fs::copy(library, &target).map_err(|error| {
        Error::Process(format!(
            "cannot copy the rules {} to {}: {error}",
            library.display(),
            root.display()
        ))
    })?;
    let library = File::open(&target)?;
    let mut hash = Sha256::new();
    std::io::copy(
        &mut std::io::BufReader::with_capacity(1 << 20, &library),
        &mut hash,
    )?;
    let mut permissions = library.metadata()?.permissions();
    permissions.set_readonly(true);
    library.set_permissions(permissions)?;
    let digest = format!("{:x}", hash.finalize());
    let receipt = json!({"sha256": digest, "abi": 1, "version": version, "platform": platform()});
    fs::write(dir.path().join("receipt.json"), receipt.to_string())?;
    let destination = root.join(&digest);
    if !destination.exists() {
        library.sync_all()?;
        fs::rename(dir.path(), &destination)?;
    }
    Ok(digest)
}

/// Makes a database run the rules `digest`. The Host creates the database if it does not exist, and
/// refuses a change that would lose rows.
pub(crate) fn publish(
    project: &ProjectLayout,
    http: &dyn HttpClient,
    server: &str,
    database: &str,
    digest: &str,
) -> Result<()> {
    let credential = crate::token::native_owner(project)?;
    let token = credential.token();
    let database = format!("{server}/v1/database/{database}");
    let mut url = format!("{database}?host_type=Native");
    let plan = format!("{database}/pre_publish?host_type=Native&style=NoColor");
    match http.post_json(&plan, Some(token), digest) {
        Ok(answer) => {
            let answer: Value = serde_json::from_str(&answer)?;
            if let Some(reason) = answer["ManualMigrate"]["reason"].as_str() {
                return Err(Error::Process(format!(
                    "these rules do not fit the saved tables. Nothing was published.\n{reason}"
                )));
            }
            let plan = &answer["AutoMigrate"];
            let (Some(breaks_clients), Some(approval)) =
                (plan["break_clients"].as_bool(), plan["token"].as_str())
            else {
                return Err(Error::Http(
                    "the Host sent no migration plan. Nothing was published.".into(),
                ));
            };
            if breaks_clients {
                println!("{}", plan["migrate_plan"].as_str().unwrap_or_default());
                url.push_str(&format!("&policy=BreakClients&token={approval}"));
            }
        }
        Err(Error::Http(reason)) if reason.contains("answered HTTP 404") => {}
        Err(error) => return Err(error),
    }
    http.publish_module(&url, token, digest.as_bytes())
}

/// The program that writes the schema that the Module declares. The profile does not change it.
fn schema_command(project: &ProjectLayout, definition: &Path) -> CommandSpec {
    module_command(project, "cargo")
        .arg("run")
        .arg("--locked")
        .arg("-p")
        .arg(ProjectLayout::MODULE_PACKAGE)
        .arg("--example")
        .arg("native_schema")
        .arg(ProjectLayout::DEPLOY_FEATURES)
        .arg("--")
        .arg(definition.to_string_lossy())
}

/// Generates bindings from the schema of the checkout's Module. It needs no Host and no database.
/// The SpacetimeDB CLI refuses the same mistakes here as the Host in a publish, such as a wrong
/// `#[default]`.
pub(crate) fn generate(
    project: &ProjectLayout,
    runner: &dyn ProcessRunner,
    spacetime: &str,
    language: &str,
    options: &[&str],
    out_dir: &Path,
) -> Result<()> {
    crate::project::create_private_dir(&project.state_dir)?;
    let scratch = tempfile::Builder::new()
        .prefix("schema-")
        .tempdir_in(&project.state_dir)?;
    let definition = scratch.path().join("definition.json");
    // The SpacetimeDB CLI wants this folder even when it reads the schema from a file.
    std::fs::create_dir(scratch.path().join("spacetimedb"))?;
    runner.run_streaming(&schema_command(project, &definition))?;
    let mut command = CommandSpec::new(spacetime)
        .arg("generate")
        .arg("--lang")
        .arg(language)
        .arg("--module-def")
        .arg(definition.to_string_lossy())
        .arg("--out-dir")
        .arg(out_dir.to_string_lossy())
        // Ignore any spacetime.json above this folder; its generate entries could change the output.
        .arg("--no-config")
        .arg("-y")
        .cwd(scratch.path());
    for option in options {
        command = command.arg(*option);
    }
    runner.run_and_wait(&command)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::fake::FakeHttp;
    use crate::proc::fake::FakeStack;
    use tempfile::TempDir;

    const SERVER: &str = "http://127.0.0.1:3000";
    const DATABASE: &str = "http://127.0.0.1:3000/v1/database/lyracore?host_type=Native";

    fn checkout(tmp: &TempDir) -> ProjectLayout {
        fs::write(tmp.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        fs::create_dir(tmp.path().join("native-host")).unwrap();
        fs::write(tmp.path().join("native-host/prepare-host.py"), "").unwrap();
        let project = ProjectLayout::from_root(tmp.path()).unwrap();
        crate::token::keep_for_test(&project);
        project
    }

    #[test]
    fn a_checkout_builds_its_rules_and_stages_them_under_their_digest() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let stack = FakeStack::new();
        let digest = prepare(&project, &stack.runner()).unwrap();
        assert_eq!(
            stack.rendered()[0],
            "cargo build --locked --release --lib -p lyracore-module --features=debug_reducers"
        );
        let image = project.rules_dir().join(&digest);
        assert_eq!(digest, format!("{:x}", Sha256::digest("rules")));
        assert_eq!(
            fs::read_to_string(image.join(file_name())).unwrap(),
            "rules"
        );
        let receipt: Value =
            serde_json::from_slice(&fs::read(image.join("receipt.json")).unwrap()).unwrap();
        assert_eq!(
            receipt,
            json!({"sha256": digest, "abi": 1, "version": "source", "platform": platform()})
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // The Host refuses rules that another user could change.
            for path in [project.rules_dir(), image] {
                assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o077, 0);
            }
        }
        // The same library again changes nothing and leaves nothing.
        assert_eq!(prepare(&project, &stack.runner()).unwrap(), digest);
        assert_eq!(fs::read_dir(project.rules_dir()).unwrap().count(), 1);
    }

    #[test]
    fn a_release_without_its_rules_names_the_missing_file() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let missing = tmp.path().join("share/rules.so");
        let error = stage(&project, &missing, "0.2.0", None).unwrap_err();
        assert!(error.to_string().contains("share/rules.so"), "{error}");
        assert_eq!(fs::read_dir(project.rules_dir()).unwrap().count(), 0);
    }

    fn planned(plan: &str) -> FakeHttp {
        FakeHttp::answering("/pre_publish?", &[plan.into()])
    }

    #[test]
    fn a_publish_approves_exactly_the_plan_that_closes_connections() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        for (breaks, url) in [
            (false, DATABASE.to_string()),
            (
                true,
                format!("{DATABASE}&policy=BreakClients&token=approved"),
            ),
        ] {
            let plan = json!({"AutoMigrate": {
                "migrate_plan": "add a column", "break_clients": breaks, "token": "approved"
            }});
            let http = planned(&plan.to_string());
            publish(&project, &http, SERVER, "lyracore", "digest").unwrap();
            assert_eq!(http.published(), [url]);
            assert!(http
                .requests()
                .iter()
                .all(|request| request.body == "digest"));
        }
    }

    #[test]
    fn rules_that_do_not_fit_the_tables_are_never_sent() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        for (answer, expected) in [
            (
                r#"{"ManualMigrate":{"reason":"a column changed its type"}}"#,
                "a column changed its type",
            ),
            (r#"{"AutoMigrate":{}}"#, "no migration plan"),
        ] {
            let http = planned(answer);
            let error = publish(&project, &http, SERVER, "lyracore", "digest").unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
            assert!(error.to_string().contains("Nothing was published"));
            assert!(http.published().is_empty());
        }
        let http = FakeHttp::refusing("/pre_publish?", "non-additive native migration");
        let error = publish(&project, &http, SERVER, "lyracore", "digest").unwrap_err();
        assert!(error.to_string().contains("non-additive"), "{error}");
        assert!(http.published().is_empty());
    }

    /// A Host without the database, which answers 404 to a plan and creates it in a publish.
    struct NewHost(FakeHttp);

    impl HttpClient for NewHost {
        fn post_json(&self, url: &str, _: Option<&str>, _: &str) -> Result<String> {
            Err(Error::Http(format!("{url} answered HTTP 404: not found")))
        }
        fn publish_module(&self, url: &str, bearer: &str, module: &[u8]) -> Result<()> {
            self.0.publish_module(url, bearer, module)
        }
    }

    #[test]
    fn a_database_that_does_not_exist_is_created() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let host = NewHost(FakeHttp::new());
        publish(&project, &host, SERVER, "lyracore", "digest").unwrap();
        assert_eq!(host.0.published(), [DATABASE]);
    }

    #[test]
    fn ambient_rust_flags_reach_neither_the_rules_nor_their_schema() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        for command in [
            build_command(&project),
            schema_command(&project, Path::new("definition.json")),
        ] {
            for variable in [
                "RUSTFLAGS",
                "CARGO_ENCODED_RUSTFLAGS",
                "CARGO_BUILD_RUSTFLAGS",
            ] {
                assert!(command.removes_env(variable), "{}", command.render());
            }
        }
    }
}
