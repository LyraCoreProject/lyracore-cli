use super::*;
use std::fs;
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum NativeMode {
    Normal,
    HotReload,
}

fn native_jwt_keys(project: &ProjectLayout, runner: &dyn ProcessRunner) -> Result<PathBuf> {
    crate::proc::require_openssl(runner)?;
    let directory = project.state_dir.join("native-jwt");
    crate::project::create_private_dir(&directory)?;
    if fs::symlink_metadata(&directory)?.file_type().is_symlink() {
        return Err(Error::State(
            "native-jwt must be a private directory, not a symlink".into(),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
    }
    let private = directory.join("id_ecdsa");
    let public = directory.join("id_ecdsa.pub");
    let mut exists = [false; 2];
    for (index, path) in [&private, &public].into_iter().enumerate() {
        match fs::symlink_metadata(path) {
            Ok(metadata) => {
                if !metadata.file_type().is_file() {
                    return Err(Error::State(format!(
                        "{} must be a regular JWT key file; no keys were replaced",
                        path.display()
                    )));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
                }
                exists[index] = true;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    if !exists[0] {
        if exists[1] {
            return Err(Error::State("Native Host JWT private key is missing while its public key exists; restore the private key instead of replacing the identity".into()));
        }
        let private_pem = Zeroizing::new(jwt_openssl(
            runner,
            &CommandSpec::new("openssl")
                .arg("genpkey")
                .arg("-algorithm")
                .arg("EC")
                .arg("-pkeyopt")
                .arg("ec_paramgen_curve:P-256")
                .arg("-pkeyopt")
                .arg("ec_param_enc:named_curve"),
        )?);
        persist_new_private_file(&directory, &private, private_pem.as_bytes())?;
    }
    jwt_openssl(
        runner,
        &CommandSpec::new("openssl")
            .arg("pkey")
            .arg("-in")
            .arg(private.to_string_lossy())
            .arg("-check")
            .arg("-noout"),
    )?;
    let derived = jwt_openssl(
        runner,
        &CommandSpec::new("openssl")
            .arg("pkey")
            .arg("-in")
            .arg(private.to_string_lossy())
            .arg("-pubout"),
    )?;
    if !exists[1] {
        persist_new_private_file(&directory, &public, derived.as_bytes())?;
    }
    let retained = jwt_openssl(
        runner,
        &CommandSpec::new("openssl")
            .arg("pkey")
            .arg("-pubin")
            .arg("-in")
            .arg(public.to_string_lossy())
            .arg("-pubout"),
    )?;
    if retained != derived {
        return Err(Error::State("Native Host JWT public and private keys do not match; restore the matching pair. No keys were replaced".into()));
    }
    Ok(directory)
}

fn jwt_openssl(runner: &dyn ProcessRunner, command: &CommandSpec) -> Result<String> {
    runner.run_and_wait(command).map_err(|error| {
        Error::Process(format!(
            "could not prepare Native Host JWT keys: {error}. No existing keys were replaced"
        ))
    })
}

fn persist_new_private_file(directory: &Path, path: &Path, bytes: &[u8]) -> Result<()> {
    let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
    temporary.write_all(bytes)?;
    match temporary.persist_noclobber(path) {
        Ok(_) => Ok(()),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error.error.into()),
    }
}

/// The Host reads it, see native-host/release-logs.patch of LyraCore.
const RELEASE_LOG_DIR: &str = "LYRACORE_RELEASE_LOG_DIR";
pub(super) const RELEASE_LOG_SUBDIR: &str = "realm";

const INFO_LOGS: &str = "[logs]\nlevel = \"info\"\n";

// The upstream standalone template has no level and supplies these seven directives.
const STOCK_LOG_DIRECTIVES: &[&str] = &[
    "directives = [",
    r#""spacetimedb=debug","#,
    r#""spacetimedb_client_api=debug","#,
    r#""spacetimedb_lib=debug","#,
    r#""spacetimedb_standalone=debug","#,
    r#""spacetimedb_commitlog=info","#,
    r#""spacetimedb_durability=info","#,
    r#""axum::rejection=trace","#,
    "]",
];

fn release_log_config(config: &str) -> Option<String> {
    let (start, header) = config
        .match_indices("[logs]\n")
        .find(|&(at, _)| at == 0 || config.as_bytes()[at - 1] == b'\n')?;
    let settings = &config[start + header.len()..];
    let end = settings.find("\n[").map_or(settings.len(), |at| at + 1);
    let directives = settings[..end]
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'));
    directives
        .eq(STOCK_LOG_DIRECTIVES.iter().copied())
        .then(|| format!("{}{INFO_LOGS}{}", &config[..start], &settings[end..]))
}

fn prepare_release_host_logs(data_dir: &Path, log: &Path) -> Result<()> {
    let config_file = data_dir.join("config.toml");
    match fs::read_to_string(&config_file) {
        Ok(config) => {
            if let Some(updated) = release_log_config(&config) {
                let mut temporary = tempfile::NamedTempFile::new_in(data_dir)?;
                temporary.write_all(updated.as_bytes())?;
                temporary
                    .persist(&config_file)
                    .map_err(|error| error.error)?;
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            persist_new_private_file(data_dir, &config_file, INFO_LOGS.as_bytes())?;
        }
        Err(error) => return Err(error.into()),
    }

    if !log.exists() {
        return Ok(());
    }
    for number in (1..=KEPT_CONSOLE_LOGS).rev() {
        let from = match number {
            1 => log.to_path_buf(),
            _ => previous_log(log, number - 1),
        };
        match fs::rename(&from, previous_log(log, number)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(Error::Process(format!(
                    "could not keep the previous Host log {}: {error}",
                    from.display()
                )))
            }
        }
    }
    Ok(())
}

/// Enough for each start that a service tries after a crash, so that the first crash stays.
const KEPT_CONSOLE_LOGS: u32 = 5;

fn previous_log(log: &Path, number: u32) -> PathBuf {
    log.with_extension(format!("log.{number}"))
}

/// `prepare-host.py`: patch the pinned SpacetimeDB checkout. With `build`, build the Host too and print
/// the path of the program.
pub(crate) fn prepare_host_command(
    project: &ProjectLayout,
    checkout: &Path,
    build: bool,
) -> CommandSpec {
    let command = CommandSpec::new("python3")
        .arg(
            project
                .root
                .join("native-host/prepare-host.py")
                .to_string_lossy(),
        )
        .arg("--checkout")
        .arg(checkout.to_string_lossy())
        .cwd(&project.root);
    if build {
        // The Host has a target folder of its own.
        command.arg("--build").env_remove("CARGO_TARGET_DIR")
    } else {
        command
    }
}

/// Whether the Host answers so because the start of the Module holds the database. A request that
/// opens the database itself gets no answer until that is done.
fn is_opening(error: &Error) -> bool {
    let message = error.to_string();
    message.contains("unable to lock database") || message.contains("request timed out")
}

/// A planned stop logs the signal before removing `unsaved`. Both records must agree.
fn logged_native_stop(log: &Path, start: u64) -> std::io::Result<bool> {
    let mut log = BufReader::new(fs::File::open(log)?);
    log.seek(SeekFrom::Start(start))?;
    for line in log.lines() {
        let line = line?;
        if line.contains("SIGTERM: stopping every Shard within ")
            || line.contains("SIGINT: stopping every Shard within ")
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The space that the Host asked for in its last low disk warning since `start`. It repeats a warning
/// each hour.
fn needed_mib(log: &Path, start: u64) -> Option<u64> {
    let mut log = BufReader::new(fs::File::open(log).ok()?);
    log.seek(SeekFrom::Start(start)).ok()?;
    let mut needed = None;
    for line in log.split(b'\n') {
        let line = line.ok()?;
        let line = String::from_utf8_lossy(&line);
        if let Some((_, numbers)) = line.split_once(" is low on disk space: ") {
            needed = numbers
                .split_once(" MiB free, ")
                .and_then(|(_, rest)| rest.split_once(" MiB needed"))
                .and_then(|(mib, _)| mib.parse().ok());
        }
    }
    needed
}

fn free_mib(directory: &Path) -> Option<u64> {
    let volume = rustix::fs::statvfs(directory).ok()?;
    Some(volume.f_bavail.saturating_mul(volume.f_frsize) >> 20)
}

/// Compares the logged need with the space that is free now, so an old warning disappears.
fn low_disk_warning(needed: Option<u64>, free: Option<u64>) -> Option<String> {
    let (needed, free) = (needed?, free?);
    (free < needed).then(|| {
        format!(
            "WARNING: low disk space: {free} MiB free, {needed} MiB needed. A full disk stops the \
             Realm. Free some space now."
        )
    })
}

impl DevManager {
    fn needed_mib(&self) -> Option<u64> {
        if self.project.release().is_none() {
            return needed_mib(
                &self.project.log_file(Component::Spacetime),
                self.state.native_log_start.unwrap_or(0),
            );
        }
        // The Host of a Release logs to a file for each day. Just after midnight the last warning
        // can be in the file before the newest.
        let directory = self.project.logs_dir.join(RELEASE_LOG_SUBDIR);
        let files = crate::cmd::logs::rolling_files(&directory).ok()?;
        files
            .iter()
            .rev()
            .take(2)
            .find_map(|log| needed_mib(log, 0))
    }

    pub(super) fn stop_was_logged(&self) -> bool {
        let log = self.project.log_file(Component::Spacetime);
        self.state
            .native_log_start
            .is_some_and(|start| logged_native_stop(&log, start).unwrap_or(false))
    }

    pub(super) fn previous_native_stop(&self) -> Result<()> {
        let log = self.project.log_file(Component::Spacetime);
        match self
            .project
            .state_dir
            .join("native-data/unsaved")
            .try_exists()
        {
            Ok(true) => Err(Error::Process(format!(
                "the Native Host is gone and did not confirm that it saved every Character. See {}",
                log.display()
            ))),
            Ok(false) if self.stop_was_logged() => Ok(()),
            _ => Err(Error::Process(format!(
                "the Native Host is gone without a record of a clean stop. See {}",
                log.display()
            ))),
        }
    }

    /// Returns a credential when watch must initialize the Realm after its first publish.
    pub(super) fn up_native(
        &mut self,
        runner: &dyn ProcessRunner,
        inspector: &dyn ProcessInspector,
        http: &dyn HttpClient,
        bind: ClientBind,
        mode: NativeMode,
    ) -> Result<Option<Credential>> {
        self.up_native_tracking_spawn(runner, inspector, http, bind, mode, &mut None)
    }

    pub(super) fn up_native_tracking_spawn(
        &mut self,
        runner: &dyn ProcessRunner,
        inspector: &dyn ProcessInspector,
        http: &dyn HttpClient,
        bind: ClientBind,
        mode: NativeMode,
        spawned: &mut Option<LoggedChild>,
    ) -> Result<Option<Credential>> {
        self.project.ensure_dirs()?;
        for component in Component::ALL {
            if let Some((record, process)) = self.recorded(component, inspector)? {
                let pid = record.pid;
                if process == RecordedProcess::Gone {
                    self.state.set(component, None);
                    continue;
                }
                let legacy = !crate::proc::is_exact(&record.identity);
                if legacy && process == RecordedProcess::Ours {
                    if let Some(identity) = inspector.identity(pid)? {
                        self.state
                            .set(component, Some(ProcessRecord { pid, identity }));
                        self.state.save(&self.project.state_file())?;
                    }
                }
                if component == Component::Gateway || !self.state.native_runtime {
                    return Err(Error::Process(
                        "a legacy local runtime is recorded; run `lyracore dev down` before starting the Native Host".into(),
                    ));
                }
            }
        }
        let current = self.status_for(Component::Spacetime, inspector)?;
        if let ComponentStatus::Unhealthy(why) = &current {
            return Err(Error::Process(format!(
                "the Native Host needs its own local process: {why}"
            )));
        }
        if current == ComponentStatus::External {
            return Err(Error::Process(format!(
                "the Native Host needs its own local process; inspect `{}` and stop the conflicting process before retrying",
                self.project.status_command()
            )));
        }
        if matches!(
            current,
            ComponentStatus::Healthy | ComponentStatus::Starting
        ) && mode == NativeMode::HotReload
            && !self.state.native_hot_reload
        {
            return Err(Error::Process(
                "the running Native Host uses a different development mode; run `lyracore dev down` first, then `lyracore dev watch` to enable Development reload".into(),
            ));
        }
        if matches!(
            current,
            ComponentStatus::Healthy | ComponentStatus::Starting
        ) && self.bind != bind
        {
            return Err(Error::Process(format!(
                "the running Native Host cannot change its listener addresses; run `{}` first",
                self.project.stop_command()
            )));
        }
        if current == ComponentStatus::Healthy
            && inspector.world_ready(&self.bind.host(), ProjectLayout::WORLD_PORT)
            && inspector.serving(&self.bind.host(), ProjectLayout::LOGON_PORT)
            && !self.state.native_start_unfinished
        {
            println!("Native Realm is already running.");
            self.print_native_status(runner, inspector)?;
            self.warn_lan();
            return Ok(None);
        }
        crate::token::require_kept(&self.project)?;
        self.bind = bind;
        self.state.client_host = self.bind.host();
        self.state.database = ProjectLayout::DATABASE.into();
        self.state.native_runtime = true;
        if !matches!(
            current,
            ComponentStatus::Healthy | ComponentStatus::Starting
        ) {
            self.state.native_hot_reload = mode == NativeMode::HotReload;
        }
        self.state.gateway = None;

        if !matches!(
            current,
            ComponentStatus::Healthy | ComponentStatus::Starting
        ) {
            self.require_local_address(inspector)?;
            for port in [ProjectLayout::LOGON_PORT, ProjectLayout::WORLD_PORT] {
                if inspector.serving(&self.bind.host(), port) {
                    return Err(Error::Process(format!(
                        "{}:{port} is already in use; the Native Host will not adopt another process",
                        self.bind.host()
                    )));
                }
            }
            let (host_bin, jwt_keys) = match self.project.release() {
                Some(release) => {
                    release.check_rules()?;
                    (release.host_bin(), native_jwt_keys(&self.project, runner)?)
                }
                None => {
                    crate::cmd::doctor::require_python(
                        runner,
                        crate::cmd::doctor::HOST_BUILD_NEEDS_PYTHON,
                    )?;
                    crate::cmd::doctor::ensure_host_toolchain(&self.project, runner)?;
                    let jwt_keys = native_jwt_keys(&self.project, runner)?;
                    let checkout = self.project.host_checkout();
                    println!("Building the Native Host...");
                    let build = prepare_host_command(&self.project, &checkout, true);
                    // Cargo can put it into another folder than `target`.
                    let printed = runner.run_streaming_stderr(&build)?;
                    let host = printed
                        .lines()
                        .next_back()
                        .filter(|path| Path::new(path).is_file());
                    let host = host.ok_or_else(|| {
                        Error::Process(format!("`{}` named no Native Host", build.render()))
                    })?;
                    (host.into(), jwt_keys)
                }
            };
            let data_dir = self.project.data_dir();
            // On non-Unix development checkouts, leave directory creation to the Host.
            if cfg!(unix) || self.project.release().is_some() {
                crate::project::create_private_dir(&data_dir)?;
            }
            let rules = self.project.rules_dir();
            crate::rules::take_over_dev_rules(&self.project)?;
            let mut command = CommandSpec::new(host_bin.to_string_lossy())
                .own_process_group()
                .arg("start")
                .arg("--listen-addr")
                .arg(self.project.stdb_listen())
                .arg("--data-dir")
                .arg(data_dir.to_string_lossy())
                .arg("--jwt-key-dir")
                .arg(jwt_keys.to_string_lossy())
                .arg("--non-interactive")
                .env("LYRACORE_RULES_DIR", rules.to_string_lossy())
                .env("LYRACORE_NATIVE_DATABASE", ProjectLayout::DATABASE)
                .env(
                    "LYRACORE_NATIVE_WORLD_ADDR",
                    ProjectLayout::world_bind(&self.bind),
                )
                .env(
                    "LYRACORE_NATIVE_LOGON_ADDR",
                    ProjectLayout::logon_bind(&self.bind),
                )
                // The Host writes the Operator's token to this file at its first start. Only its
                // owner may create a database.
                .env(
                    "LYRACORE_NATIVE_OPERATOR_TOKEN",
                    self.project.token_file().to_string_lossy(),
                )
                .cwd(&self.project.root);
            command = match mode {
                NativeMode::HotReload => command.env("LYRACORE_NATIVE_DEV", "1"),
                NativeMode::Normal => command.env_remove("LYRACORE_NATIVE_DEV"),
            };
            let log = self.project.log_file(Component::Spacetime);
            if self.project.release().is_some() {
                prepare_release_host_logs(&data_dir, &log)?;
                command = command.env(
                    RELEASE_LOG_DIR,
                    self.project
                        .logs_dir
                        .join(RELEASE_LOG_SUBDIR)
                        .to_string_lossy(),
                );
            }
            self.state.native_log_start = match fs::metadata(log) {
                Ok(metadata) => Some(metadata.len()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(0),
                Err(_) => None,
            };
            // The watcher finishes its own start.
            self.state.native_start_unfinished = mode == NativeMode::Normal;
            // Persist the boundary even if the Host exits before we can record its identity.
            self.state.save(&self.project.state_file())?;
            let (record, child) =
                self.spawn_recorded(Component::Spacetime, &command, runner, inspector)?;
            *spawned = Some(child);
            self.state.spacetime = Some(record);
            self.state.save(&self.project.state_file())?;
        }
        let started = Instant::now();
        self.wait_for_port(Component::Spacetime, inspector)?;
        self.state.save(&self.project.state_file())?;
        // The Host has written the token by now.
        let credential = crate::token::retain_native_owner(&self.project)?;
        self.wait_for_database(inspector, http, &credential, started)?;
        if mode == NativeMode::HotReload {
            return Ok(Some(credential));
        }
        self.publish(runner, http)?;
        self.initialize_native(inspector, http, &credential)?;
        self.state.native_start_unfinished = false;
        self.state.save(&self.project.state_file())?;
        Ok(None)
    }

    /// Waits until the Host has opened the database. The Host answers HTTP before that, but the start
    /// of the Module holds the database until every Creature stands, and a publish or a call gives up
    /// after ten seconds. Once the database is open, nothing but a publish holds it.
    fn wait_for_database(
        &mut self,
        inspector: &dyn ProcessInspector,
        http: &dyn HttpClient,
        credential: &Credential,
        started: Instant,
    ) -> Result<()> {
        let url = format!(
            "{}/v1/database/{}/sql",
            self.project.stdb_uri(),
            ProjectLayout::DATABASE
        );
        let mut progress = Progress::new(started);
        loop {
            let answer = http.post_json(
                &url,
                Some(credential.token()),
                "SELECT table_id FROM st_table WHERE table_id = 1",
            );
            self.still_running(Component::Spacetime, inspector)?;
            // Every other refusal is for the publish: it creates a database that does not exist, and
            // repairs one whose Module could not start.
            if !answer.is_err_and(|error| is_opening(&error)) {
                return Ok(());
            }
            if started.elapsed() >= self.native_timeout {
                return Err(Error::Process(format!(
                    "the Realm is still starting after {} s. See {} and check `{}` before retrying.",
                    self.native_timeout.as_secs(),
                    self.project.log_file(Component::Spacetime).display(),
                    self.project.status_command()
                )));
            }
            progress.tell("the Realm is starting");
            sleep(Duration::from_millis(200));
        }
    }

    pub(super) fn initialize_native(
        &mut self,
        inspector: &dyn ProcessInspector,
        http: &dyn HttpClient,
        credential: &Credential,
    ) -> Result<()> {
        self.claim_operator(http, credential)?;
        for (reducer, arguments) in [
            ("debug_repair_after_publish", vec![]),
            ("install_guid_range", vec![serde_json::json!(0)]),
        ] {
            call_as_operator(
                &self.project,
                http,
                credential,
                ProjectLayout::DATABASE,
                reducer,
                &arguments,
            )?;
        }
        self.provision_realm(http, credential)?;
        // The game listeners can come up after the HTTP listener and the publish.
        let started = Instant::now();
        let mut progress = Progress::new(started);
        while !inspector.world_ready(&self.bind.host(), ProjectLayout::WORLD_PORT) {
            self.still_running(Component::Spacetime, inspector)?;
            if started.elapsed() >= self.native_timeout {
                return Err(Error::Process(format!(
                    "the Native Host did not return a world authentication challenge; check the Module's Operator identity and {}",
                    self.project.log_file(Component::Spacetime).display()
                )));
            }
            progress.tell("the game ports are opening");
            sleep(Duration::from_millis(200));
        }
        println!(
            "Native Realm is ready on {}. State: {}",
            self.bind.host(),
            self.project.data_dir().display()
        );
        self.warn_lan();
        let imported = import::world_was_imported(&self.project);
        match self.project.release() {
            Some(release) => {
                println!(
                    "Debug commands are compiled into this Release ({}). Only you, the Operator, can call them.",
                    release.manifest.module_features.join(", ")
                );
                if !imported {
                    println!("Before play, run `lyracore import`.");
                }
            }
            None if imported => {}
            None => println!("Before play, run `lyracore import`, then `lyracore dev check`."),
        }
        Ok(())
    }

    fn warn_lan(&self) {
        if self.bind.option().is_some() {
            println!("Other devices on this network can now reach the Realm.");
            println!("LyraCore must not be reachable from the internet. See the LAN play page in the documentation.");
        }
    }

    pub(super) fn print_native_status(
        &self,
        runner: &dyn ProcessRunner,
        inspector: &dyn ProcessInspector,
    ) -> Result<()> {
        let host = self.status_for(Component::Spacetime, inspector)?;
        println!(
            "Native Host: {host:?} (HTTP {})",
            self.project.stdb_listen()
        );
        if self.state.native_hot_reload {
            println!("Development reload enabled.");
        }
        for (name, port) in [
            ("logon", ProjectLayout::LOGON_PORT),
            ("world", ProjectLayout::WORLD_PORT),
        ] {
            println!(
                "{name} {}:{port}: {}",
                self.bind.host(),
                if inspector.serving(&self.bind.host(), port) {
                    "listening"
                } else {
                    "stopped"
                }
            );
        }
        println!(
            "Shard {}: {}",
            ProjectLayout::DATABASE,
            self.database_health(runner, &host, ProjectLayout::DATABASE)
        );
        let data_dir = self.project.data_dir();
        if let Some(warning) = low_disk_warning(
            self.needed_mib(),
            // The Host measures the volume of `replicas`, which it makes at its first start.
            free_mib(&data_dir.join("replicas")).or_else(|| free_mib(&data_dir)),
        ) {
            println!("{warning}");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::dev::tests::project;
    use crate::http::fake::FakeHttp;
    use crate::own_host::OwnHost;
    use crate::proc::fake::{Call, FakeStack};
    use tempfile::TempDir;

    #[test]
    fn the_last_low_disk_warning_counts_while_the_space_is_still_low() {
        let tmp = TempDir::new().unwrap();
        let log = tmp.path().join("spacetime.log");
        assert_eq!(needed_mib(&log, 0), None);
        let mut lines = b"INFO started\n\xff\n".to_vec();
        fs::write(&log, &lines).unwrap();
        assert_eq!(needed_mib(&log, 0), None);
        for needed in [6000, 6250] {
            lines.extend_from_slice(
                format!(
                    "WARN lifecycle.rs:7: Replica 1 is low on disk space: 5120 MiB free, \
                     {needed} MiB needed. A full disk stops the Realm. Free some space now\n"
                )
                .as_bytes(),
            );
        }
        lines.extend_from_slice(b"INFO Captured snapshot\n");
        fs::write(&log, &lines).unwrap();
        assert_eq!(needed_mib(&log, 0), Some(6250));
        // A Source Checkout keeps the runs before this one in the same log.
        assert_eq!(needed_mib(&log, lines.len() as u64), None);

        let warning = low_disk_warning(Some(6250), Some(5000)).unwrap();
        assert!(
            warning.contains("5000 MiB free, 6250 MiB needed"),
            "{warning}"
        );
        assert_eq!(low_disk_warning(Some(6250), Some(6250)), None);
        assert_eq!(low_disk_warning(None, Some(1)), None);
        assert!(free_mib(tmp.path()).is_some());
    }

    #[test]
    fn a_release_reads_the_low_disk_warning_from_the_hosts_daily_log() {
        let tmp = TempDir::new().unwrap();
        let project = release_project(&tmp);
        let directory = project.logs_dir.join(RELEASE_LOG_SUBDIR);
        let dev = DevManager::new(project).unwrap();
        assert_eq!(dev.needed_mib(), None);
        fs::create_dir_all(&directory).unwrap();
        let log = |day: u8, needed: u32| {
            let line = format!(
                "WARN Replica 1 is low on disk space: 1 MiB free, {needed} MiB needed. A\n"
            );
            fs::write(directory.join(format!("host.2026-12-{day}.log")), line).unwrap();
        };
        log(24, 6000);
        log(25, 6250);
        assert_eq!(dev.needed_mib(), Some(6250));
        fs::write(directory.join("host.2026-12-26.log"), "INFO started\n").unwrap();
        assert_eq!(dev.needed_mib(), Some(6250));
        fs::write(directory.join("host.2026-12-27.log"), "INFO started\n").unwrap();
        assert_eq!(dev.needed_mib(), None);
    }

    #[test]
    fn real_jwt_bootstrap_generates_a_private_pair() {
        let tmp = TempDir::new().unwrap();
        let project = project(&tmp);
        let directory = native_jwt_keys(&project, &crate::proc::RealProcessRunner).unwrap();
        assert!(directory.join("id_ecdsa").is_file());
        assert!(directory.join("id_ecdsa.pub").is_file());
        let parameters = crate::proc::RealProcessRunner
            .run_and_wait(
                &CommandSpec::new("openssl")
                    .arg("ec")
                    .arg("-pubin")
                    .arg("-in")
                    .arg(directory.join("id_ecdsa.pub").to_string_lossy())
                    .arg("-param_out"),
            )
            .unwrap();
        assert!(parameters.contains(
            "-----BEGIN EC PARAMETERS-----\nBggqhkjOPQMBBw==\n-----END EC PARAMETERS-----"
        ));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
                0o700
            );
            for name in ["id_ecdsa", "id_ecdsa.pub"] {
                assert_eq!(
                    fs::metadata(directory.join(name))
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o600
                );
            }
        }
    }

    #[test]
    fn real_jwt_bootstrap_reuses_both_keys_on_restart() {
        let tmp = TempDir::new().unwrap();
        let project = project(&tmp);
        let runner = crate::proc::RealProcessRunner;
        let directory = native_jwt_keys(&project, &runner).unwrap();
        let private = Zeroizing::new(fs::read(directory.join("id_ecdsa")).unwrap());
        let public = fs::read(directory.join("id_ecdsa.pub")).unwrap();
        native_jwt_keys(&project, &runner).unwrap();
        assert!(fs::read(directory.join("id_ecdsa")).unwrap() == *private);
        assert!(fs::read(directory.join("id_ecdsa.pub")).unwrap() == public);
    }

    #[test]
    fn real_jwt_bootstrap_derives_a_missing_public_key_without_rotating_private_key() {
        let tmp = TempDir::new().unwrap();
        let project = project(&tmp);
        let runner = crate::proc::RealProcessRunner;
        let directory = native_jwt_keys(&project, &runner).unwrap();
        let private = Zeroizing::new(fs::read(directory.join("id_ecdsa")).unwrap());
        let public = fs::read(directory.join("id_ecdsa.pub")).unwrap();
        fs::remove_file(directory.join("id_ecdsa.pub")).unwrap();
        native_jwt_keys(&project, &runner).unwrap();
        assert!(fs::read(directory.join("id_ecdsa")).unwrap() == *private);
        assert!(fs::read(directory.join("id_ecdsa.pub")).unwrap() == public);
    }

    #[test]
    fn real_jwt_bootstrap_refuses_a_mismatched_pair_without_replacing_either_key() {
        let tmp = TempDir::new().unwrap();
        let other = TempDir::new().unwrap();
        let project = project(&tmp);
        let runner = crate::proc::RealProcessRunner;
        let directory = native_jwt_keys(&project, &runner).unwrap();
        let other_project = self::project(&other);
        let other_directory = native_jwt_keys(&other_project, &runner).unwrap();
        let private = Zeroizing::new(fs::read(directory.join("id_ecdsa")).unwrap());
        let other_public = fs::read(other_directory.join("id_ecdsa.pub")).unwrap();
        fs::write(directory.join("id_ecdsa.pub"), &other_public).unwrap();
        let error = native_jwt_keys(&project, &runner).unwrap_err();
        assert!(error.to_string().contains("do not match"));
        assert!(fs::read(directory.join("id_ecdsa")).unwrap() == *private);
        assert!(fs::read(directory.join("id_ecdsa.pub")).unwrap() == other_public);
    }

    #[test]
    fn real_jwt_bootstrap_refuses_corrupt_private_key_without_replacing_it() {
        let tmp = TempDir::new().unwrap();
        let project = project(&tmp);
        let runner = crate::proc::RealProcessRunner;
        let directory = native_jwt_keys(&project, &runner).unwrap();
        let public = fs::read(directory.join("id_ecdsa.pub")).unwrap();
        fs::write(directory.join("id_ecdsa"), b"invalid private PEM").unwrap();
        let error = native_jwt_keys(&project, &runner).unwrap_err();
        let message = error.to_string();
        assert!(matches!(error, Error::Process(_)));
        assert!(message.contains(directory.join("id_ecdsa").to_string_lossy().as_ref()));
        assert!(message.contains("No existing keys were replaced"));
        assert!(!message.contains("OpenSSL 3 or newer"));
        assert!(fs::read(directory.join("id_ecdsa")).unwrap() == b"invalid private PEM");
        assert!(fs::read(directory.join("id_ecdsa.pub")).unwrap() == public);
    }

    #[test]
    fn real_jwt_bootstrap_refuses_a_public_key_without_its_private_key() {
        let tmp = TempDir::new().unwrap();
        let project = project(&tmp);
        let runner = crate::proc::RealProcessRunner;
        let directory = native_jwt_keys(&project, &runner).unwrap();
        let public = fs::read(directory.join("id_ecdsa.pub")).unwrap();
        fs::remove_file(directory.join("id_ecdsa")).unwrap();
        let error = native_jwt_keys(&project, &runner).unwrap_err();
        assert!(error.to_string().contains("restore the private key"));
        assert!(fs::read(directory.join("id_ecdsa.pub")).unwrap() == public);
        assert!(!directory.join("id_ecdsa").exists());
    }

    #[test]
    fn openssl_failure_stops_native_start_before_build_or_spawn() {
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(project(&tmp)).unwrap();
        let stack = FakeStack::new().fail_on("openssl", "not found");
        let error = dev
            .up_native(
                &stack.runner(),
                &stack.inspector(),
                &FakeHttp::new(),
                ClientBind::Loopback,
                NativeMode::HotReload,
            )
            .unwrap_err();
        assert!(error.to_string().contains("OpenSSL 3 or newer"));
        assert!(!stack
            .calls()
            .iter()
            .any(|call| matches!(call, Call::Spawn { .. } | Call::Stream(_))));
    }

    /// `up` as the program runs it, with the check before each send of the token.
    fn guarded_up(dev: &mut DevManager, stack: &FakeStack, http: &FakeHttp) -> Result<()> {
        let (root, release) = (dev.project.root.clone(), dev.project.release().cloned());
        let project = || match &release {
            Some(release) => ProjectLayout::from_project_folder(&root, release.clone()),
            None => ProjectLayout::from_root(&root),
        };
        let inspector = stack.inspector();
        dev.up(
            &OwnHost {
                inner: &stack.runner(),
                inspector: &inspector,
                project: &project,
                any_port: false,
            },
            &inspector,
            &OwnHost {
                inner: http,
                inspector: &inspector,
                project: &project,
                any_port: false,
            },
            ClientBind::Loopback,
        )
    }

    fn up(dev: &mut DevManager, stack: &FakeStack) -> Result<Option<crate::token::Credential>> {
        dev.up_native(
            &stack.runner(),
            &stack.inspector(),
            &FakeHttp::new(),
            ClientBind::Loopback,
            NativeMode::HotReload,
        )
    }

    #[test]
    fn missing_build_tools_stop_native_start_before_keys_or_build() {
        for (stack, expected) in [
            (
                FakeStack::new().fail_on("python3 --version", "not found"),
                "Install Python 3",
            ),
            (
                FakeStack::new()
                    .fail_on("cargo +1.97.1", "no such command: `+1.97.1`")
                    .fail_on("rustup", "not found"),
                "needs rustup",
            ),
            (
                FakeStack::new().fail_on("cargo +1.97.1", "toolchain '1.97.1' is not installed"),
                "still fails",
            ),
        ] {
            let tmp = TempDir::new().unwrap();
            let mut dev = DevManager::new(project(&tmp)).unwrap();
            let error = up(&mut dev, &stack).unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
            assert!(!tmp.path().join(".lyracore/native-jwt").exists());
            assert!(!stack
                .rendered()
                .iter()
                .any(|call| call.contains("prepare-host.py")));
            assert!(!stack
                .calls()
                .iter()
                .any(|call| matches!(call, Call::Spawn { .. })));
        }
    }

    #[test]
    fn native_start_installs_a_missing_host_toolchain_with_rustup() {
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(project(&tmp)).unwrap();
        let stack = FakeStack::new().fail_until(
            "cargo +1.97.1 --version",
            "toolchain '1.97.1' is not installed",
            "rustup toolchain install 1.97.1 --profile minimal",
        );
        let _ = up(&mut dev, &stack);
        let rendered = stack.rendered();
        let install = rendered
            .iter()
            .position(|call| call == "rustup toolchain install 1.97.1 --profile minimal")
            .expect("startup installs the Host toolchain");
        let build = rendered
            .iter()
            .position(|call| call.contains("prepare-host.py"))
            .expect("startup builds after the install");
        assert!(install < build);
    }

    #[test]
    fn key_generation_failure_does_not_advise_restoring_nonexistent_keys() {
        let tmp = TempDir::new().unwrap();
        let project = project(&tmp);
        let stack = FakeStack::new().fail_on("openssl genpkey", "EC generation unavailable");
        let error = native_jwt_keys(&project, &stack.runner()).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("EC generation unavailable"));
        assert!(!message.contains("restore"));
        assert_eq!(
            fs::read_dir(project.state_dir.join("native-jwt"))
                .unwrap()
                .count(),
            0
        );
    }

    #[test]
    fn unsupported_openssl_fails_before_creating_keys_or_starting_the_host() {
        for version in ["LibreSSL 3.3.6", "OpenSSL 1.1.1w", "unknown crypto tool"] {
            let tmp = TempDir::new().unwrap();
            let mut dev = DevManager::new(project(&tmp)).unwrap();
            let stack = FakeStack::new().with_stdout("openssl version", version);
            let error = dev
                .up_native(
                    &stack.runner(),
                    &stack.inspector(),
                    &FakeHttp::new(),
                    ClientBind::Loopback,
                    NativeMode::HotReload,
                )
                .unwrap_err();
            assert!(error.to_string().contains("OpenSSL 3 or newer"));
            assert!(error.to_string().contains(version));
            assert!(!dev.project.state_dir.join("native-jwt").exists());
            assert!(!stack
                .calls()
                .iter()
                .any(|call| matches!(call, Call::Spawn { .. } | Call::Stream(_))));
        }
    }

    #[test]
    fn native_start_preserves_configured_certificate_authority() {
        let tmp = TempDir::new().unwrap();
        let project = project(&tmp);
        let config = project.state_dir.join("native-data/config.toml");
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        let configured = "[certificate-authority]\njwt-priv-key-path = '/existing/private'\njwt-pub-key-path = '/existing/public'\n";
        fs::write(&config, configured).unwrap();
        let mut dev = DevManager::new(project).unwrap();
        let stack = FakeStack::new();
        dev.up_native(
            &stack.runner(),
            &stack.inspector(),
            &FakeHttp::new(),
            ClientBind::Loopback,
            NativeMode::HotReload,
        )
        .unwrap();
        let calls = stack.calls();
        let host = calls
            .iter()
            .find_map(|call| match call {
                Call::Spawn { spec, .. } => Some(spec),
                _ => None,
            })
            .unwrap();
        assert!(host.args().windows(2).any(|args| args[0] == "--jwt-key-dir"
            && args[1] == dev.project.state_dir.join("native-jwt").to_string_lossy()));
        assert!(!host
            .args()
            .iter()
            .any(|arg| arg == "--jwt-pub-key-path" || arg == "--jwt-priv-key-path"));
        assert_eq!(fs::read_to_string(config).unwrap(), configured);
    }

    #[cfg(unix)]
    #[test]
    fn native_up_makes_an_existing_state_directory_private() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(project(&tmp)).unwrap();
        let state_dir = &dev.project.state_dir;
        fs::create_dir_all(state_dir).unwrap();
        fs::set_permissions(state_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let stack = FakeStack::new();

        dev.up(
            &stack.runner(),
            &stack.inspector(),
            &FakeHttp::new(),
            ClientBind::Loopback,
        )
        .unwrap();

        for dir in [
            dev.project.state_dir.clone(),
            dev.project.logs_dir.clone(),
            dev.project.state_dir.join("native-data"),
        ] {
            let mode = fs::metadata(&dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", dir.display());
        }
    }

    #[test]
    fn native_up_runs_one_host_and_publishes_one_shard() {
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(project(&tmp)).unwrap();
        let stack = FakeStack::new();
        let http = FakeHttp::new();
        dev.up(
            &stack.runner(),
            &stack.inspector(),
            &http,
            ClientBind::Loopback,
        )
        .unwrap();
        let calls = stack.calls();
        let spawned: Vec<_> = calls
            .iter()
            .filter_map(|call| match call {
                Call::Spawn { spec, .. } => Some(spec),
                _ => None,
            })
            .collect();
        assert_eq!(spawned.len(), 1);
        // The path that the build printed.
        let host = dev
            .project
            .root
            .join("target/release/spacetimedb-standalone");
        assert_eq!(spawned[0].program(), host.to_string_lossy());
        assert_eq!(spawned[0].env_value("LYRACORE_NATIVE_DEV"), None);
        assert_eq!(spawned[0].env_value(RELEASE_LOG_DIR), None);
        assert!(spawned[0].removes_env("LYRACORE_NATIVE_DEV"));
        assert_eq!(
            spawned[0].env_value("LYRACORE_RULES_DIR"),
            Some(&*dev.project.rules_dir().to_string_lossy())
        );
        assert_eq!(
            spawned[0].env_value("LYRACORE_NATIVE_DATABASE"),
            Some("lyracore")
        );
        assert_eq!(
            spawned[0].env_value("LYRACORE_NATIVE_LOGON_ADDR"),
            Some("127.0.0.1:3724")
        );
        assert_eq!(
            spawned[0].env_value("LYRACORE_NATIVE_WORLD_ADDR"),
            Some("127.0.0.1:8085")
        );
        assert_eq!(
            spawned[0].env_value("LYRACORE_NATIVE_OPERATOR_TOKEN"),
            Some(&*dev.project.token_file().to_string_lossy())
        );
        assert!(!stack
            .rendered()
            .iter()
            .any(|cmd| cmd.contains("lyracore-gateway")));
        assert_eq!(
            http.published(),
            ["http://127.0.0.1:3000/v1/database/lyracore?host_type=Native"]
        );
        assert!(dev.state.gateway.is_none());
        assert!(dev.state.native_runtime);
        let pid = dev.state.spacetime.as_ref().unwrap().pid;
        dev.down(&stack.runner(), &stack.inspector(), false)
            .unwrap();
        assert_eq!(stack.terminated(), [pid]);
        for port in [3000, 3724, 8085] {
            assert!(!stack.inspector().serving("127.0.0.1", port));
        }
    }

    #[test]
    fn a_start_takes_over_the_rules_of_an_older_dev_watch() {
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(project(&tmp)).unwrap();
        let (rules, old) = (
            dev.project.rules_dir(),
            dev.project.state_dir.join("dev-native-rules"),
        );
        let library = tmp.path().join("library");
        let [first, second, damaged] = ["first", "second", "damaged"].map(|bytes| {
            fs::write(&library, bytes).unwrap();
            crate::rules::stage(&dev.project, &library, "development", None).unwrap()
        });
        fs::rename(&rules, &old).unwrap();
        fs::remove_file(old.join(&damaged).join("receipt.json")).unwrap();
        let readable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        fs::set_permissions(old.join(&first), readable).unwrap();
        // A publish of the newer CLI put these rules there, and the Host of the older one missed them.
        fs::write(&library, "second").unwrap();
        crate::rules::stage(&dev.project, &library, "source", None).unwrap();

        up(&mut dev, &FakeStack::new()).unwrap();

        // Nobody can make the damaged rules again, so only the user deletes them.
        assert!(old.join(&damaged).is_dir());
        assert_eq!(fs::read_dir(&old).unwrap().count(), 1);
        assert!(!rules.join(damaged).exists());
        for digest in [first, second] {
            let receipt = fs::read_to_string(rules.join(digest).join("receipt.json")).unwrap();
            assert!(receipt.contains("development"), "{receipt}");
        }
    }

    #[test]
    fn native_start_refuses_an_external_node_before_building_or_publishing() {
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(project(&tmp)).unwrap();
        let stack = FakeStack::new().with_port(3000);
        assert!(dev
            .up(
                &stack.runner(),
                &stack.inspector(),
                &FakeHttp::new(),
                ClientBind::Loopback,
            )
            .is_err());
        assert!(stack.calls().is_empty());
    }

    #[test]
    fn a_fresh_native_realm_publishes_and_provisions_as_the_same_local_identity() {
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(project(&tmp)).unwrap();
        let stack = FakeStack::new();
        let http = FakeHttp::new();
        guarded_up(&mut dev, &stack, &http).unwrap();
        let credential = crate::token::operator(&dev.project).unwrap();
        let token = credential.token();
        let requests = http.requests();
        assert!(requests
            .iter()
            .filter(|request| request.url.contains("/v1/database/lyracore"))
            .all(|request| request.bearer.as_deref() == Some(token)));
        assert_eq!(http.published().len(), 1);
        assert_eq!(
            std::fs::read_to_string(dev.project.native_cli_config()).unwrap(),
            format!("spacetimedb_token = \"{token}\"\n")
        );
        assert!(stack
            .rendered()
            .iter()
            .all(|command| !command.contains(token)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for path in [dev.project.token_file(), dev.project.native_cli_config()] {
                assert_eq!(
                    std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                    0o600
                );
            }
        }
    }

    #[test]
    fn a_start_without_the_token_file_keeps_the_saved_operator() {
        for interrupted in [true, false] {
            let tmp = TempDir::new().unwrap();
            let mut dev = DevManager::new(project(&tmp)).unwrap();
            let stack = FakeStack::new();
            let saved = crate::token::keep_for_test(&dev.project);
            guarded_up(&mut dev, &stack, &FakeHttp::new()).unwrap();
            if interrupted {
                dev.state.native_start_unfinished = true;
                dev.state.save(&dev.project.state_file()).unwrap();
            } else {
                dev.down(&stack.runner(), &stack.inspector(), false)
                    .unwrap();
            }
            fs::remove_file(dev.project.token_file()).unwrap();
            fs::create_dir_all(dev.project.data_dir().join("replicas/1")).unwrap();
            let calls = stack.calls().len();

            let mut again = DevManager::new(dev.project).unwrap();
            let http = FakeHttp::new();
            let error = guarded_up(&mut again, &stack, &http)
                .unwrap_err()
                .to_string();

            assert!(error.contains("no Operator token"), "{error}");
            assert_eq!(stack.calls().len(), calls);
            assert!(http.requests().is_empty());
            // The command in the message writes the same token again.
            let (_, command) = error.rsplit_once("again:\n").unwrap();
            let mut shell = std::process::Command::new("sh");
            assert!(shell.args(["-c", command]).status().unwrap().success());
            let kept = crate::token::native_owner(&again.project).unwrap();
            assert_eq!(kept.token(), saved);
            guarded_up(&mut again, &stack, &http).unwrap();
        }
    }

    #[test]
    fn a_release_starts_its_prebuilt_host_and_module_without_building_and_stops_it() {
        let tmp = TempDir::new().unwrap();
        let release = crate::release::tests::release(
            &tmp.path().join("release"),
            &crate::release::tests::manifest(),
        );
        let folder =
            crate::cmd::init::run_with_port(&tmp.path().join("realm"), Some(&release), 13001)
                .unwrap();
        let project = ProjectLayout::from_project_folder(&folder, release.clone()).unwrap();
        let mut dev = DevManager::new(project).unwrap();
        let stack = FakeStack::new();
        let http = FakeHttp::new();

        guarded_up(&mut dev, &stack, &http).unwrap();

        let calls = stack.calls();
        let spawned = calls
            .iter()
            .find_map(|call| match call {
                Call::Spawn { spec, .. } => Some(spec),
                _ => None,
            })
            .unwrap();
        assert_eq!(spawned.program(), release.host_bin().to_string_lossy());
        assert!(spawned.render().contains("--listen-addr 127.0.0.1:13001"));
        assert!(http
            .requests()
            .iter()
            .all(|r| r.url.starts_with("http://127.0.0.1:13001/")));
        assert_eq!(http.published().len(), 1);
        let rendered = stack.rendered();
        for absent in ["python3", "cargo", "prepare-host", "generate", "login show"] {
            assert!(
                rendered.iter().all(|call| !call.contains(absent)),
                "a Release ran `{absent}`: {rendered:?}"
            );
        }
        assert!(http
            .requests()
            .iter()
            .any(|request| request.url.ends_with("/call/debug_repair_after_publish")));

        dev.down(&stack.runner(), &stack.inspector(), false)
            .unwrap();
        assert_eq!(stack.terminated().len(), 1);
    }

    fn release_project(tmp: &TempDir) -> ProjectLayout {
        use crate::release::tests::{manifest, release};

        let release = release(&tmp.path().join("release"), &manifest());
        let folder = crate::cmd::init::run(&tmp.path().join("realm"), Some(&release)).unwrap();
        ProjectLayout::from_project_folder(&folder, release).unwrap()
    }

    #[test]
    fn release_start_uses_info_and_keeps_the_previous_host_logs() {
        let tmp = TempDir::new().unwrap();
        let project = release_project(&tmp);
        project.ensure_dirs().unwrap();
        let log = project.log_file(Component::Spacetime);
        let previous = log.with_extension("log.1");
        fs::write(&log, "previous run").unwrap();
        for number in 1..=5 {
            fs::write(previous_log(&log, number), format!("run {number}")).unwrap();
        }
        let config = project.state_dir.join("native-data/config.toml");
        let mut dev = DevManager::new(project).unwrap();
        let stack = FakeStack::new();
        let mut start = || {
            dev.up(
                &stack.runner(),
                &stack.inspector(),
                &FakeHttp::new(),
                ClientBind::Loopback,
            )
            .unwrap();
        };

        start();
        assert_eq!(fs::read_to_string(config).unwrap(), INFO_LOGS);
        assert_eq!(fs::read_to_string(&previous).unwrap(), "previous run");
        for number in 2..=5 {
            let kept = fs::read_to_string(previous_log(&log, number)).unwrap();
            assert_eq!(kept, format!("run {}", number - 1));
        }
        assert!(!previous_log(&log, 6).exists());
        assert!(!log.exists());
        let calls = stack.calls();
        let host = calls
            .iter()
            .find_map(|call| match call {
                Call::Spawn { spec, .. } => Some(spec),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            host.env_value(RELEASE_LOG_DIR),
            log.parent().unwrap().join(RELEASE_LOG_SUBDIR).to_str()
        );

        fs::write(&log, "current run").unwrap();
        start();
        assert_eq!(fs::read_to_string(log).unwrap(), "current run");
        assert_eq!(fs::read_to_string(previous).unwrap(), "previous run");
    }

    #[test]
    fn only_the_generated_log_directives_are_replaced_on_upgrade() {
        let other_settings = "[websocket]\nidle-timeout = \"30s\"\n";
        let old_logs = format!(
            "[logs]\n# Host defaults\n{}\n",
            STOCK_LOG_DIRECTIVES.join("\n")
        );
        assert_eq!(
            release_log_config(&format!("{old_logs}{other_settings}")),
            Some(format!("{INFO_LOGS}{other_settings}"))
        );
        assert_eq!(release_log_config("[logs]\nlevel = \"debug\"\n"), None);
        let custom = old_logs.replace("axum::rejection=trace", "axum::rejection=warn");
        assert_eq!(release_log_config(&custom), None);
    }

    #[test]
    fn ps_failure_during_start_stops_only_the_new_child() {
        for reads in [0, 1] {
            let tmp = TempDir::new().unwrap();
            let mut dev = DevManager::new(release_project(&tmp)).unwrap();
            let stack = FakeStack::new().fail_identity_after(reads);
            let error = dev
                .up(
                    &stack.runner(),
                    &stack.inspector(),
                    &FakeHttp::new(),
                    ClientBind::Loopback,
                )
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("procps") && !error.contains("exited"),
                "{error}"
            );
            assert_eq!(stack.terminated(), [4001]);
            assert!(RuntimeState::load(&dev.project.state_file())
                .unwrap()
                .spacetime
                .is_none());
            assert!(!stack
                .inspector()
                .serving("127.0.0.1", ProjectLayout::STDB_PORT));
        }
    }

    #[test]
    fn failed_inspection_neither_forgets_nor_signals_a_recorded_host() {
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(release_project(&tmp)).unwrap();
        let stack = FakeStack::new().fail_identity_after(0);
        let host = ProcessRecord {
            pid: 42,
            identity: "native-host".into(),
        };
        dev.state.spacetime = Some(host.clone());
        dev.state.native_runtime = true;
        for result in [
            dev.status(&stack.runner(), &stack.inspector()),
            dev.down(&stack.runner(), &stack.inspector(), false),
            dev.up(
                &stack.runner(),
                &stack.inspector(),
                &FakeHttp::new(),
                ClientBind::Loopback,
            ),
        ] {
            assert!(result.unwrap_err().to_string().contains("procps"));
        }
        assert_eq!(dev.state.spacetime, Some(host));
        assert!(stack.calls().is_empty());
    }

    #[test]
    fn a_damaged_release_starts_no_host_and_makes_no_data() {
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(release_project(&tmp)).unwrap();
        fs::remove_file(dev.project.release().unwrap().rules()).unwrap();
        let stack = FakeStack::new();
        let error = guarded_up(&mut dev, &stack, &FakeHttp::new()).unwrap_err();
        assert!(error.to_string().contains("is damaged"), "{error}");
        assert!(stack.calls().is_empty(), "{:?}", stack.rendered());
        assert!(!dev.project.has_data());
    }

    #[test]
    fn failed_release_start_stops_the_host_it_launched() {
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(release_project(&tmp)).unwrap();
        let stack = FakeStack::new();
        let error = dev
            .up(
                &stack.runner(),
                &stack.inspector(),
                &FakeHttp::refusing("?host_type=Native", "publish failed"),
                ClientBind::Loopback,
            )
            .unwrap_err()
            .to_string();

        assert!(error.contains("publish failed"), "{error}");
        assert_eq!(stack.terminated().len(), 1);
        assert!(RuntimeState::load(&dev.project.state_file())
            .unwrap()
            .spacetime
            .is_none());
        for port in [3000, 3724, 8085] {
            assert!(!stack.inspector().serving("127.0.0.1", port));
        }
    }

    #[test]
    fn failed_release_start_leaves_an_existing_host_running() {
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(release_project(&tmp)).unwrap();
        let host = ProcessRecord {
            pid: 42,
            identity: "native-host".into(),
        };
        crate::token::keep_for_test(&dev.project);
        dev.state.spacetime = Some(host.clone());
        dev.state.native_runtime = true;
        let stack = FakeStack::new()
            .with_process(host.pid, &host.identity)
            .with_port(ProjectLayout::STDB_PORT);
        let error = dev
            .up(
                &stack.runner(),
                &stack.inspector(),
                &FakeHttp::refusing("?host_type=Native", "publish failed"),
                ClientBind::Loopback,
            )
            .unwrap_err()
            .to_string();

        assert!(error.contains("publish failed"), "{error}");
        assert!(stack.terminated().is_empty());
        assert_eq!(dev.state.spacetime, Some(host));
        assert!(stack
            .inspector()
            .serving("127.0.0.1", ProjectLayout::STDB_PORT));
    }

    fn recorded_host(tmp: &TempDir, pid: u32, identity: &str) -> DevManager {
        let mut dev = DevManager::new(release_project(tmp)).unwrap();
        dev.state.spacetime = Some(ProcessRecord {
            pid,
            identity: identity.into(),
        });
        dev.state.native_runtime = true;
        dev.shutdown_timeout = Duration::from_millis(1);
        dev
    }

    fn start(dev: &mut DevManager, stack: &FakeStack) -> Result<()> {
        dev.up(
            &stack.runner(),
            &stack.inspector(),
            &FakeHttp::new(),
            ClientBind::Loopback,
        )
    }

    #[test]
    fn start_works_when_another_process_has_the_recorded_pid() {
        let tmp = TempDir::new().unwrap();
        let mut dev = recorded_host(&tmp, 42, "boot:before:100");
        let stack = FakeStack::new().with_process(42, "boot:after:100");
        start(&mut dev, &stack).unwrap();
        assert!(stack.terminated().is_empty());
        assert_ne!(dev.state.spacetime.unwrap().pid, 42);
    }

    #[test]
    fn stop_never_signals_a_pid_reused_during_the_same_boot() {
        let tmp = TempDir::new().unwrap();
        let mut dev = recorded_host(&tmp, 42, "boot:now:100");
        let stack = FakeStack::new().with_process(42, "boot:now:200");
        dev.down(&stack.runner(), &stack.inspector(), false)
            .unwrap_err();
        assert!(stack.terminated().is_empty());
        assert!(dev.state.spacetime.is_none());
    }

    #[test]
    fn a_host_that_cli_0_1_0_started_is_adopted_and_can_be_stopped() {
        let recorded = "Thu Aug 7 10:23:45 2026 spacetimedb-sta";
        for start_first in [false, true] {
            let tmp = TempDir::new().unwrap();
            let mut dev = recorded_host(&tmp, 42, recorded);
            let stack = FakeStack::new()
                .with_process(42, "boot:now:100")
                .with_legacy_identity(42, recorded)
                .with_port(ProjectLayout::STDB_PORT)
                .with_port(ProjectLayout::LOGON_PORT)
                .with_port(ProjectLayout::WORLD_PORT);
            if start_first {
                start(&mut dev, &stack).unwrap();
                let saved = RuntimeState::load(&dev.project.state_file()).unwrap();
                assert_eq!(saved.spacetime.unwrap().identity, "boot:now:100");
            }
            dev.down(&stack.runner(), &stack.inspector(), false)
                .unwrap();
            assert_eq!(stack.terminated(), [42]);
        }
    }

    #[test]
    fn a_failed_start_of_a_checkout_fails_again_until_its_cause_is_gone() {
        let tmp = TempDir::new().unwrap();
        let stack = FakeStack::new();
        let up = |http: &FakeHttp| {
            let mut dev = DevManager::new(project(&tmp)).unwrap();
            guarded_up(&mut dev, &stack, http)
        };
        for hosts in 1..=2 {
            let http = FakeHttp::refusing("/pre_publish?", "the column `level` changed");
            let error = up(&http).unwrap_err().to_string();
            assert!(error.contains("does not take these rules"), "{error}");
            assert_eq!(stack.terminated().len(), hosts);
        }
        let http = FakeHttp::new();
        up(&http).unwrap();
        assert_eq!(http.published().len(), 1);
    }

    #[test]
    fn a_start_goes_on_where_an_interrupted_one_ended() {
        struct Interrupted;
        impl HttpClient for Interrupted {
            fn post_json(&self, url: &str, bearer: Option<&str>, body: &str) -> Result<String> {
                FakeHttp::new().post_json(url, bearer, body)
            }
            fn publish_module(&self, _: &str, _: &str, _: &[u8]) -> Result<()> {
                panic!("Ctrl+C")
            }
        }
        let tmp = TempDir::new().unwrap();
        let stack = FakeStack::new();
        let up = |http: &dyn HttpClient| {
            DevManager::new(project(&tmp)).unwrap().up(
                &stack.runner(),
                &stack.inspector(),
                http,
                ClientBind::Loopback,
            )
        };
        let interrupted = std::panic::AssertUnwindSafe(|| up(&Interrupted));
        assert!(std::panic::catch_unwind(interrupted).is_err());
        // Its Host still runs, with the rules from before.
        assert!(stack.terminated().is_empty());
        let http = FakeHttp::new();
        up(&http).unwrap();
        assert_eq!(http.published().len(), 1);
        up(&http).unwrap();
        assert_eq!(http.published().len(), 1, "the Realm is up");
        let spawns = stack.calls().into_iter();
        assert_eq!(
            spawns.filter(|c| matches!(c, Call::Spawn { .. })).count(),
            1
        );
    }

    #[test]
    fn only_a_foreground_start_passes_on_status_78_before_readiness() {
        for (foreground, code, expected) in [(true, 78, 78), (true, 42, 1), (false, 78, 1)] {
            let tmp = TempDir::new().unwrap();
            let mut dev = DevManager::new(release_project(&tmp)).unwrap();
            let stack = FakeStack::new().exiting_during_start(code);
            let start = if foreground {
                DevManager::run_in_foreground
            } else {
                DevManager::up
            };
            let error = start(
                &mut dev,
                &stack.runner(),
                &stack.inspector(),
                &FakeHttp::new(),
                ClientBind::Loopback,
            )
            .unwrap_err();
            assert_eq!(error.exit_code(), expected);
            assert!(error.to_string().contains("exited during startup"));
            assert!(stack.terminated().is_empty());
        }
    }

    #[test]
    fn a_foreground_start_passes_on_only_status_78_after_readiness() {
        let tmp = TempDir::new().unwrap();
        let dev = DevManager::new(release_project(&tmp)).unwrap();
        for (code, expected) in [(78, 78), (42, 1)] {
            let child = std::process::Command::new("sh")
                .args(["-c", &format!("exit {code}")])
                .spawn()
                .unwrap();
            let error = dev.wait_for_end(LoggedChild::Real(child)).unwrap_err();
            assert_eq!(error.exit_code(), expected);
        }
    }

    #[test]
    fn a_foreground_start_fails_unless_the_host_ended_with_a_clean_stop() {
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(release_project(&tmp)).unwrap();
        let stack = FakeStack::new();
        let error = dev
            .run_in_foreground(
                &stack.runner(),
                &stack.inspector(),
                &FakeHttp::new(),
                ClientBind::Loopback,
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains("SIGKILL"), "{error}");
        assert!(stack.terminated().is_empty());

        let host = || crate::proc::LoggedChild::Fake(4001, stack.runner());
        fs::write(dev.project.log_file(Component::Spacetime), PLANNED_STOP).unwrap();
        dev.wait_for_end(host()).unwrap();
        fs::write(dev.project.state_dir.join("native-data/unsaved"), "").unwrap();
        dev.wait_for_end(host()).unwrap_err();
    }

    /// Another command stops the Host during the first request of the start.
    struct StoppedMeanwhile(PathBuf);

    impl HttpClient for StoppedMeanwhile {
        fn post_json(&self, _: &str, _: Option<&str>, _: &str) -> Result<String> {
            fs::write(&self.0, PLANNED_STOP)?;
            Err(Error::Http("connection refused".into()))
        }

        fn publish_module(&self, _: &str, _: &str, _: &[u8]) -> Result<()> {
            unreachable!()
        }
    }

    #[test]
    fn a_foreground_start_succeeds_if_another_command_stopped_the_realm() {
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(release_project(&tmp)).unwrap();
        let stack = FakeStack::new();
        let http = StoppedMeanwhile(dev.project.log_file(Component::Spacetime));
        let mut start = || {
            dev.run_in_foreground(
                &stack.runner(),
                &stack.inspector(),
                &http,
                ClientBind::Loopback,
            )
        };
        start().unwrap();
        fs::write(http.0.parent().unwrap().join("../native-data/unsaved"), "").unwrap();
        start().unwrap_err();

        fs::remove_file(dev.project.state_dir.join("native-data/unsaved")).unwrap();
        let error = dev
            .up(
                &stack.runner(),
                &stack.inspector(),
                &http,
                ClientBind::Loopback,
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains("another command stopped it"), "{error}");
        assert!(dev.state.spacetime.is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn readiness_reaches_a_socket_with_a_path_and_an_abstract_one() {
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::net::{SocketAddr, UnixDatagram};
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("notify");
        let name = format!("lyracore-notify-{}", std::process::id());
        let abstract_address = SocketAddr::from_abstract_name(&name).unwrap();
        for (receiver, socket) in [
            (UnixDatagram::bind(&path).unwrap(), path.into_os_string()),
            (
                UnixDatagram::bind_addr(&abstract_address).unwrap(),
                format!("@{name}").into(),
            ),
        ] {
            receiver
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            notify(&socket).unwrap();
            let mut message = [0; 16];
            let length = receiver.recv(&mut message).unwrap();
            assert_eq!(&message[..length], b"READY=1");
        }
    }

    #[test]
    fn a_foreground_start_refuses_a_realm_that_already_runs() {
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(release_project(&tmp)).unwrap();
        let stack = FakeStack::new();
        dev.up(
            &stack.runner(),
            &stack.inspector(),
            &FakeHttp::new(),
            ClientBind::Loopback,
        )
        .unwrap();
        let error = dev
            .run_in_foreground(
                &stack.runner(),
                &stack.inspector(),
                &FakeHttp::new(),
                ClientBind::Loopback,
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains("already runs"), "{error}");
        assert!(stack.terminated().is_empty());
        assert!(dev.state.spacetime.is_some());
    }

    fn started(tmp: &TempDir, stack: &FakeStack) -> DevManager {
        let mut dev = DevManager::new(project(tmp)).unwrap();
        dev.up(
            &stack.runner(),
            &stack.inspector(),
            &FakeHttp::new(),
            ClientBind::Loopback,
        )
        .unwrap();
        dev
    }

    #[test]
    fn a_stop_after_which_characters_can_return_to_their_last_save_fails() {
        let tmp = TempDir::new().unwrap();
        let stack = FakeStack::new();
        let mut dev = started(&tmp, &stack);
        let data = dev.project.state_dir.join("native-data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("unsaved"), "").unwrap();
        let log = dev.project.log_file(Component::Spacetime);
        let mut down = || dev.down(&stack.runner(), &stack.inspector(), false);
        let error = down().unwrap_err().to_string();
        assert!(error.contains("last save"), "{error}");
        let error = down().unwrap_err();
        assert_eq!(error.exit_code(), crate::error::EXIT_FAILURE);
        assert!(error.to_string().contains(log.to_str().unwrap()), "{error}");
        assert_eq!(stack.terminated().len(), 1);
    }

    const PLANNED_STOP: &str = "INFO SIGTERM: stopping every Shard within 10s\n";

    #[test]
    fn an_already_stopped_native_host_with_a_clean_stop_record_succeeds() {
        let tmp = TempDir::new().unwrap();
        let dev = started(&tmp, &FakeStack::new());
        fs::write(dev.project.log_file(Component::Spacetime), PLANNED_STOP).unwrap();

        // A fresh inspector no longer finds the PID recorded at startup.
        let stack = FakeStack::new();
        for _ in 0..2 {
            let mut dev = DevManager::new(project(&tmp)).unwrap();
            dev.down(&stack.runner(), &stack.inspector(), false)
                .unwrap();
            assert!(dev.state.spacetime.is_none());
        }
        assert!(stack.terminated().is_empty());
    }

    #[test]
    fn a_native_host_gone_without_a_clean_stop_fails_even_with_an_older_stop_in_the_log() {
        let tmp = TempDir::new().unwrap();
        let layout = project(&tmp);
        fs::create_dir_all(&layout.logs_dir).unwrap();
        let log = layout.log_file(Component::Spacetime);
        fs::write(&log, PLANNED_STOP).unwrap();
        started(&tmp, &FakeStack::new());
        let stack = FakeStack::new();
        for _ in 0..2 {
            let mut dev = DevManager::new(project(&tmp)).unwrap();
            let error = dev
                .down(&stack.runner(), &stack.inspector(), false)
                .unwrap_err();
            assert_eq!(error.exit_code(), crate::error::EXIT_FAILURE);
            let error = error.to_string();
            assert!(
                error.contains("without a record of a clean stop"),
                "{error}"
            );
            assert!(error.contains(log.to_str().unwrap()), "{error}");
            assert!(dev.state.spacetime.is_none());
        }
        assert!(stack.terminated().is_empty());
    }

    #[test]
    fn an_unsaved_marker_overrides_the_planned_stop_log_for_a_dead_host() {
        let tmp = TempDir::new().unwrap();
        let mut dev = started(&tmp, &FakeStack::new());
        let log = dev.project.log_file(Component::Spacetime);
        fs::write(&log, PLANNED_STOP).unwrap();
        let data = dev.project.state_dir.join("native-data");
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join("unsaved"), "").unwrap();

        let stack = FakeStack::new();
        let error = dev
            .down(&stack.runner(), &stack.inspector(), false)
            .unwrap_err();
        assert_eq!(error.exit_code(), crate::error::EXIT_FAILURE);
        let error = error.to_string();
        assert!(
            error.contains("did not confirm that it saved every Character"),
            "{error}"
        );
        assert!(error.contains(log.to_str().unwrap()), "{error}");
        assert!(stack.terminated().is_empty());
    }

    #[test]
    fn a_stop_that_the_host_outlives_fails_and_can_be_repeated() {
        let tmp = TempDir::new().unwrap();
        let stack = FakeStack::new().ignoring_signals();
        let mut dev = started(&tmp, &stack);
        dev.shutdown_timeout = Duration::from_millis(1);
        for signals in 1..=2 {
            let error = dev
                .down(&stack.runner(), &stack.inspector(), false)
                .unwrap_err()
                .to_string();
            assert!(error.contains("still runs"), "{error}");
            assert_eq!(stack.terminated().len(), signals);
        }
    }

    const OPENING: &str = "http://127.0.0.1:3000/v1/database/lyracore/sql answered HTTP 500 Internal Server Error: error starting database: unable to lock database c200 for initialization";

    /// A Host whose database gives these answers before it opens.
    struct OpeningHost {
        stack: FakeStack,
        answers: std::sync::Mutex<Vec<&'static str>>,
        dies: bool,
        http: FakeHttp,
    }

    impl OpeningHost {
        fn new(answers: &[&'static str]) -> Self {
            Self {
                stack: FakeStack::new(),
                answers: std::sync::Mutex::new(answers.to_vec()),
                dies: false,
                http: FakeHttp::new(),
            }
        }

        fn up(&self, dev: &mut DevManager) -> Result<()> {
            dev.up(
                &self.stack.runner(),
                &self.stack.inspector(),
                self,
                ClientBind::Loopback,
            )
        }

        fn published(&self) -> bool {
            !self.http.published().is_empty()
        }
    }

    impl HttpClient for OpeningHost {
        fn publish_module(&self, url: &str, bearer: &str, wasm: &[u8]) -> Result<()> {
            self.http.publish_module(url, bearer, wasm)
        }

        fn post_json(&self, url: &str, bearer: Option<&str>, body: &str) -> Result<String> {
            if url.ends_with("/sql") {
                assert!(
                    !self.published(),
                    "asked for the database after the publish"
                );
                if self.dies {
                    // The first process of a `FakeStack`.
                    self.stack.runner().terminate(4001)?;
                }
                if let Some(answer) = self.answers.lock().unwrap().pop() {
                    return Err(Error::Http(answer.into()));
                }
            } else if url.contains("/call/") {
                assert!(
                    self.answers.lock().unwrap().is_empty(),
                    "{url} came too early"
                );
            }
            self.http.post_json(url, bearer, body)
        }
    }

    #[test]
    fn a_start_waits_for_a_database_that_is_still_opening() {
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(project(&tmp)).unwrap();
        let host = OpeningHost::new(&[
            OPENING,
            "cannot complete request to http://127.0.0.1:3000/v1/database/lyracore/sql: request timed out",
            OPENING,
        ]);
        host.up(&mut dev).unwrap();
        assert!(host.answers.lock().unwrap().is_empty());
        assert!(host.published());
    }

    #[test]
    fn a_database_that_does_not_exist_or_could_not_start_is_published_at_once() {
        for answer in [
            "http://127.0.0.1:3000/v1/database/lyracore/sql answered HTTP 404: `lyracore` not found",
            "http://127.0.0.1:3000/v1/database/lyracore/sql answered HTTP 500: no such module",
        ] {
            let tmp = TempDir::new().unwrap();
            let mut dev = DevManager::new(project(&tmp)).unwrap();
            let host = OpeningHost::new(&[answer]);
            host.up(&mut dev).unwrap();
            assert!(host.published());
        }
    }

    #[test]
    fn a_host_that_dies_while_its_database_opens_fails_the_start_at_once() {
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(project(&tmp)).unwrap();
        let mut host = OpeningHost::new(&[OPENING, OPENING]);
        host.dies = true;
        let error = host.up(&mut dev).unwrap_err().to_string();
        assert!(error.contains("exited during startup"), "{error}");
        assert_eq!(host.answers.lock().unwrap().len(), 1);
        assert!(!host.published());
    }

    #[test]
    fn a_start_that_outlasts_its_deadline_says_so_in_plain_words() {
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(project(&tmp)).unwrap();
        dev.native_timeout = Duration::from_millis(50);
        let host = OpeningHost::new(&[OPENING; 10]);
        let error = host.up(&mut dev).unwrap_err().to_string();
        assert!(error.contains("still starting"), "{error}");
        assert!(error.contains("lyracore dev status"), "{error}");
        assert!(!error.contains("keeps running"), "{error}");
        assert!(!error.contains("unable to lock"), "{error}");
        assert!(!host.published());
    }

    #[test]
    fn an_open_world_port_without_a_challenge_does_not_pass_startup() {
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(project(&tmp)).unwrap();
        dev.native_timeout = Duration::from_millis(1);
        let stack = FakeStack::new().without_world_challenge();
        let error = dev
            .up(
                &stack.runner(),
                &stack.inspector(),
                &FakeHttp::new(),
                ClientBind::Loopback,
            )
            .unwrap_err();
        assert!(
            error.to_string().contains("authentication challenge"),
            "{error}"
        );
    }

    #[test]
    fn an_address_that_this_machine_does_not_have_starts_nothing() {
        for bind in [
            ClientBind::parse_lan("192.168.1.20").unwrap(),
            ClientBind::parse_vpn("100.101.102.103").unwrap(),
        ] {
            let tmp = TempDir::new().unwrap();
            let mut dev = DevManager::new(project(&tmp)).unwrap();
            let host = bind.host();
            let stack = FakeStack::new().without_address(&host);
            let error = dev
                .up(&stack.runner(), &stack.inspector(), &FakeHttp::new(), bind)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(&format!("{host} is not an address of this machine")),
                "{error}"
            );
            assert!(stack.calls().is_empty(), "{:?}", stack.calls());
        }
    }

    #[test]
    fn an_unchanged_native_host_is_reused_but_cannot_change_its_bind() {
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(project(&tmp)).unwrap();
        let stack = FakeStack::new();
        let http = FakeHttp::new();
        dev.up(
            &stack.runner(),
            &stack.inspector(),
            &http,
            ClientBind::Loopback,
        )
        .unwrap();
        let first = stack.calls().len();
        dev.up(
            &stack.runner(),
            &stack.inspector(),
            &http,
            ClientBind::Loopback,
        )
        .unwrap();
        assert!(!stack.calls()[first..]
            .iter()
            .any(|call| matches!(call, Call::Spawn { .. } | Call::Stream(_))));
        let error = dev
            .up(
                &stack.runner(),
                &stack.inspector(),
                &http,
                ClientBind::parse_lan("192.168.1.20").unwrap(),
            )
            .unwrap_err();
        assert!(error.to_string().contains("cannot change"));
    }
}
