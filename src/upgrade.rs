//! `smelt upgrade`: check for and install newer smelt builds.
//!
//! Stable checks share the changelog feed and fall back to GitHub's
//! `releases/latest` redirect. `smelt-upgrade` downloads, verifies and swaps the
//! executable. A running smelt keeps
//! executing its old image; the next launch uses the new one.
//!
//! The unstable channel does the same with the build of the last commit of
//! `main` that passed its tests, which `publish-main.yml` publishes.
//!
//! Installs hold an exclusive lock next to the executable, so concurrent
//! sessions never download or build the same upgrade twice. An install keeps
//! running if smelt quits meanwhile, and keeps the lock until it ends.
//!
//! `--json` preserves [`Report`] fields for completed foreground commands.
//! Background startup and status reads return the same [`Snapshot`] envelope.
//! Older sessions run the new binary's CLI, so keep report fields backward
//! compatible (see `json_report_keeps_its_field_names`).

use smelt_harness::releases;
mod status;
mod unstable;

use semver::Version;
use serde::{Deserialize, Serialize};
use smelt_cli::{Flag, Matches};
use smelt_core::build_info::BuildInfo;
use smelt_upgrade::{main_build, Archive, Identity, Program};
use status::{Snapshot, Stage, Status};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const WEB_URL: &str = "https://github.com/leonardcser/smelt";
const REPO_URL: &str = "https://github.com/leonardcser/smelt.git";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

pub struct UpgradeArgs {
    channel: Option<Channel>,
    json: bool,
    background: bool,
    worker: bool,
    policy: InstallPolicy,
    command: Option<UpgradeCommand>,
}

impl UpgradeArgs {
    pub fn read(matches: &Matches) -> Self {
        Self {
            channel: matches.value("channel").map(|channel| match channel {
                "unstable" => Channel::Unstable,
                _ => Channel::Stable,
            }),
            json: matches.flag("json"),
            background: matches.flag("background"),
            worker: matches.flag("worker"),
            policy: match matches.value("policy") {
                Some("auto") => InstallPolicy::Auto,
                _ => InstallPolicy::Always,
            },
            command: matches.command().map(|(name, _)| match name {
                "check" => UpgradeCommand::Check,
                _ => UpgradeCommand::Status,
            }),
        }
    }
}

/// The `smelt upgrade` subcommand.
pub fn command() -> smelt_cli::Command {
    smelt_cli::Command::new("upgrade")
        .about("Upgrade smelt from GitHub releases or main")
        .flag(
            Flag::new("channel")
                .value("CHANNEL")
                .choices(&["stable", "unstable"])
                .global()
                .help("Upgrade channel to check or install from [default: the `autoupgrade_channel` setting]"),
        )
        .flag(
            Flag::new("json")
                .global()
                .help("Print one JSON status line on stdout instead of text"),
        )
        .flag(
            Flag::new("background")
                .help("Start or follow an upgrade without waiting for installation"),
        )
        .flag(Flag::new("worker").hidden())
        .flag(
            Flag::new("policy")
                .value("POLICY")
                .choices(&["always", "auto"])
                .default_value("always")
                .global()
                .hidden(),
        )
        .conflict("background", "worker")
        .command(smelt_cli::Command::new("check").about("Check for updates without installing"))
        .command(
            smelt_cli::Command::new("status")
                .about("Show shared installation progress without contacting GitHub"),
        )
}

enum UpgradeCommand {
    Check,
    Status,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    Stable,
    Unstable,
}

#[derive(Debug, Clone, Copy)]
enum InstallPolicy {
    Always,
    Auto,
}

struct InstallOptions {
    channel: Channel,
    policy: InstallPolicy,
    acknowledge: bool,
}

enum Outcome {
    Complete(Report),
    Following(Snapshot),
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum WorkerReply {
    Snapshot(Snapshot),
    Error { error: String },
}

/// Outcome of a check or an install.
#[derive(Debug, Serialize)]
struct Report {
    channel: Channel,
    /// Identity of the binary that produced this report, as `--version` prints it.
    current: String,
    /// Newest build on the channel: a release tag or `main@<sha>`.
    latest: String,
    /// Whether `latest` is newer than `current`.
    update: bool,
    /// Whether the update may install without asking: a published build
    /// replacing itself with another.
    auto_install: bool,
    /// Build that this run installed.
    #[serde(skip_serializing_if = "Option::is_none")]
    installed: Option<String>,
    #[serde(skip)]
    archive: Option<Archive>,
}

/// The running binary.
struct Build {
    display: String,
    version: Version,
    published: bool,
    sha: Option<String>,
    target: Option<String>,
}

impl Build {
    fn current() -> Self {
        Self::of(&crate::build::INFO)
    }

    fn of(build: &BuildInfo) -> Self {
        let version = parse_version(build.release_version());
        Self {
            display: build.display.to_owned(),
            version: version.unwrap_or(Version::new(0, 0, 0)),
            published: build.published,
            sha: build.revision.map(str::to_owned),
            target: build.target.map(archive_target),
        }
    }

    fn target(&self) -> Result<&str, String> {
        self.target
            .as_deref()
            .ok_or_else(|| "smelt build target is unknown; cannot pick a release asset".into())
    }
}

/// Where releases and source live. Tests point this at a local server.
#[derive(Clone)]
struct Source {
    web: String,
    repo: String,
    feed: String,
    cache: PathBuf,
    force: bool,
}

impl Default for Source {
    fn default() -> Self {
        Self {
            web: WEB_URL.to_string(),
            repo: REPO_URL.to_string(),
            feed: releases::FEED_URL.to_string(),
            cache: releases::cache_dir(),
            force: true,
        }
    }
}

/// Write a line to stderr, ignoring a closed pipe. The caller may have quit
/// while the upgrade runs on; a broken pipe must not abort it.
fn say_err(line: std::fmt::Arguments) {
    let _ = writeln!(std::io::stderr(), "{line}");
}

/// Write a line to stdout, ignoring a closed pipe.
fn say_out(line: std::fmt::Arguments) {
    let _ = writeln!(std::io::stdout(), "{line}");
}

/// What the user's settings say about upgrades.
pub struct Configured {
    pub channel: Channel,
    /// Upgrades may install by themselves.
    pub installs: bool,
}

/// Runs `smelt upgrade`. `configured` reads the user's settings; it runs only
/// when `--channel` is absent and the command needs a channel.
pub async fn run_upgrade_command(
    args: UpgradeArgs,
    configured: impl FnOnce() -> Result<Configured, String>,
) {
    match execute(&args, configured).await {
        Ok(_) if args.worker => {}
        Ok(Outcome::Complete(report)) if args.json => print_json(&report),
        Ok(Outcome::Complete(report)) => print_report(&report, args.command.is_some()),
        Ok(Outcome::Following(snapshot)) if args.json => print_json(&snapshot),
        Ok(Outcome::Following(snapshot)) => say_out(format_args!("{}", snapshot.text())),
        Err(error) => {
            if args.worker {
                print_json(&WorkerReply::Error { error });
            } else {
                say_err(format_args!("error: {error}"));
            }
            std::process::exit(1);
        }
    }
}

fn print_json(value: &impl Serialize) {
    say_out(format_args!(
        "{}",
        serde_json::to_string(value).expect("upgrade reply serializes")
    ));
}

async fn execute(
    args: &UpgradeArgs,
    configured: impl FnOnce() -> Result<Configured, String>,
) -> Result<Outcome, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot locate smelt: {e}"))?;
    if matches!(args.command, Some(UpgradeCommand::Status)) {
        return Snapshot::read(&exe, crate::build::INFO.display).map(Outcome::Following);
    }
    let Configured { channel, installs } = match args.channel {
        Some(channel) => Configured {
            channel,
            installs: true,
        },
        None => configured()?,
    };
    let only_checks = matches!(args.command, Some(UpgradeCommand::Check))
        || matches!(args.policy, InstallPolicy::Auto) && !installs;
    if args.background && !only_checks {
        return start_background(channel, args.policy)
            .await
            .map(Outcome::Following);
    }
    let client = smelt_llm::http_client_builder()
        .user_agent(concat!("smelt-upgrade/", env!("CARGO_PKG_VERSION")))
        .build()
        .unwrap_or_else(|_| smelt_llm::http_client());
    let source = Source {
        force: matches!(args.policy, InstallPolicy::Always),
        ..Source::default()
    };
    let build = Build::current();
    if only_checks {
        return check(&client, &source, &build, channel)
            .await
            .map(Outcome::Complete);
    }
    upgrade_inner(
        &client,
        &source,
        &build,
        &exe,
        InstallOptions {
            channel,
            policy: args.policy,
            acknowledge: args.worker,
        },
    )
    .await
}

fn print_report(report: &Report, check_only: bool) {
    if let Some(installed) = &report.installed {
        say_out(format_args!(
            "upgraded to {installed}; restart smelt to use it"
        ));
    } else if !check_only && !report.update {
        say_out(format_args!("smelt is up to date ({})", report.current));
    } else {
        let channel = match report.channel {
            Channel::Stable => "stable",
            Channel::Unstable => "unstable",
        };
        say_out(format_args!("channel: {channel}"));
        say_out(format_args!("current: {}", report.current));
        say_out(format_args!("latest:  {}", report.latest));
        let status = if report.update {
            "update available"
        } else {
            "up to date"
        };
        say_out(format_args!("status:  {status}"));
    }
}

async fn check(
    client: &reqwest::Client,
    source: &Source,
    build: &Build,
    channel: Channel,
) -> Result<Report, String> {
    let (latest, update, archive) = match channel {
        Channel::Stable => {
            let cache = releases::refresh(client, &source.cache, &source.feed, source.force).await;
            let tag = match cache.latest() {
                Some(version) => format!("v{version}"),
                None => latest_stable_tag(client, &source.web).await?,
            };
            let update = parse_version(&tag).is_some_and(|latest| latest > build.version);
            let archive = build.target.as_deref().map(|target| Archive {
                release: format!("{}/releases/download/{tag}", source.web),
                file: format!("smelt-{target}.tar.gz"),
                identity: Identity::Version(tag.clone()),
            });
            (tag, update, archive)
        }
        Channel::Unstable => {
            let (commit, update) = unstable::check(source, build).await?;
            let archive = main_build::archive(&source.web, "smelt", build.target()?, &commit);
            (
                format!("main@{}", short_sha(&commit)),
                update,
                Some(archive),
            )
        }
    };
    Ok(Report {
        channel,
        current: build.display.clone(),
        latest,
        update,
        auto_install: update && build.published,
        installed: None,
        archive,
    })
}

async fn upgrade_inner(
    client: &reqwest::Client,
    source: &Source,
    build: &Build,
    exe: &Path,
    options: InstallOptions,
) -> Result<Outcome, String> {
    let InstallOptions {
        channel,
        policy,
        acknowledge,
    } = options;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    let program = program(exe);
    let lock = loop {
        if let Some(lock) = program.try_lock()? {
            break lock;
        }
        if let Some(status) = status::read(exe)? {
            if status.running {
                let snapshot = Snapshot {
                    current: build.display.clone(),
                    status: Some(status),
                };
                if acknowledge {
                    print_json(&snapshot);
                }
                return Ok(Outcome::Following(snapshot));
            }
        }
        // A status reader briefly holds a shared lock, or the installer is
        // finishing. Neither is an active operation to follow.
        if tokio::time::Instant::now() >= deadline {
            return Err("upgrade lock is changing owners; retry the command".into());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    let previous = status::read(exe).ok().flatten();
    let mut status = Status::new(exe, Some(channel), Stage::Checking);
    status.failed_target = previous.and_then(|status| status.failed_target);
    status.save()?;
    if acknowledge {
        print_json(&Snapshot {
            current: build.display.clone(),
            status: Some(status.clone()),
        });
    }
    let result: Result<Report, String> = async {
        let mut report = check(client, source, build, channel).await?;
        status.target = Some(report.latest.clone());
        if !report.update {
            status.target = Some(report.current.clone());
            status.stage(Stage::UpToDate);
            return Ok(report);
        }
        let wanted = match policy {
            InstallPolicy::Always => true,
            InstallPolicy::Auto => {
                report.auto_install && status.failed_target.as_deref() != Some(&report.latest)
            }
        };
        if !wanted {
            status.stage(Stage::Available);
            return Ok(report);
        }
        build.target()?;
        let archive = report.archive.as_ref().ok_or("no archive to install")?;
        say_err(format_args!("downloading {}...", archive.file));
        let version = program
            .install(&lock, archive, &mut |step| status.step(step))
            .await?;
        say_err(format_args!("installed to {}", exe.display()));
        status.target = Some(version.clone());
        report.installed = Some(version);
        status.failed_target = None;
        status.stage(Stage::Installed);
        Ok(report)
    }
    .await;
    if let Err(err) = &result {
        status.error = Some(err.clone());
        if status.stage.tried_build() {
            status.failed_target = status.target.clone();
        }
        status.stage(Stage::Failed);
    }
    result.map(Outcome::Complete)
}

/// The worker acknowledges only after acquiring the installation lock and
/// publishing status. It has no terminal or inherited UI output pipes.
async fn start_background(channel: Channel, policy: InstallPolicy) -> Result<Snapshot, String> {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let exe = std::env::current_exe().map_err(|e| format!("cannot locate smelt: {e}"))?;
    if let Ok(snapshot) = Snapshot::read(&exe, crate::build::INFO.display) {
        if snapshot.status.as_ref().is_some_and(|s| s.running) {
            return Ok(snapshot);
        }
    }
    let mut command = tokio::process::Command::new(&exe);
    command
        .args([
            "upgrade",
            "--worker",
            "--channel",
            match channel {
                Channel::Stable => "stable",
                Channel::Unstable => "unstable",
            },
            "--policy",
            match policy {
                InstallPolicy::Always => "always",
                InstallPolicy::Auto => "auto",
            },
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    detach_worker(command.as_std_mut());
    let mut child = command
        .spawn()
        .map_err(|e| format!("start upgrade worker: {e}"))?;
    let mut stdout = BufReader::new(child.stdout.take().expect("worker stdout piped"));
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(10), stdout.read_line(&mut line))
        .await
        .map_err(|_| {
            "upgrade worker did not acknowledge startup; inspect `smelt upgrade status`".to_string()
        })?
        .map_err(|e| format!("read upgrade worker: {e}"))?;
    if line.is_empty() {
        let exit = child
            .wait()
            .await
            .map_err(|e| format!("wait for upgrade worker: {e}"))?;
        return Err(format!("upgrade worker exited before startup ({exit})"));
    }
    match serde_json::from_str(&line)
        .map_err(|e| format!("invalid upgrade worker response: {e}"))?
    {
        WorkerReply::Snapshot(snapshot) => Ok(snapshot),
        WorkerReply::Error { error } => Err(error),
    }
}

fn detach_worker(command: &mut Command) {
    smelt_tools::process::without_controlling_terminal(command);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
    }
}

async fn latest_stable_tag(client: &reqwest::Client, web: &str) -> Result<String, String> {
    let response = client
        .head(format!("{web}/releases/latest"))
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("github request failed: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("github returned {}", response.status()));
    }
    release_tag(response.url().path())
        .ok_or_else(|| "github has no stable smelt release".to_string())
}

/// Tag of a `/releases/tag/vX.Y.Z` page path. Prereleases and tags of other
/// release series are rejected.
fn release_tag(path: &str) -> Option<String> {
    let (_, tag) = path.trim_end_matches('/').rsplit_once("/releases/tag/")?;
    let version = Version::parse(tag.strip_prefix('v')?).ok()?;
    (version.pre.is_empty() && version.build.is_empty()).then(|| tag.to_string())
}

/// Release archive target for a build target. Linux builds are static musl
/// ones, so glibc builds from source upgrade to the same archive.
fn archive_target(target: &str) -> String {
    match target.strip_suffix("-linux-gnu") {
        Some(arch) => format!("{arch}-linux-musl"),
        None => target.to_owned(),
    }
}

/// Remove what interrupted upgrades left next to the executable.
pub fn cleanup_stale_staging() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    if status::read(&exe).is_ok_and(|status| status.is_some_and(|s| s.running)) {
        return;
    }
    program(&exe).remove_stale_staging();
}

fn program(exe: &Path) -> Program {
    Program {
        name: "smelt",
        exe: exe.to_path_buf(),
    }
}

fn parse_version(value: &str) -> Option<Version> {
    let value = value.trim();
    Version::parse(value.strip_prefix('v').unwrap_or(value)).ok()
}

fn short_sha(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

#[cfg(test)]
mod tests {
    use super::*;
    use smelt_core::build_info::SOURCE_VERSION;
    use std::fs;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// A build of `version`, which is on top of the release `tag`.
    fn build(version: &'static str, tag: Option<&'static str>) -> Build {
        Build::of(&BuildInfo {
            version,
            sha: Some("abc1234"),
            revision: Some("abc1234"),
            date: None,
            target: Some("x86_64-unknown-linux-musl"),
            tag,
            commits: 0,
            dirty: false,
            published: false,
            display: tag.unwrap_or(version),
        })
    }

    fn release_build(version: &'static str) -> Build {
        Build {
            display: format!("v{version}"),
            published: true,
            ..build(version, None)
        }
    }

    fn source(server: &MockServer) -> Source {
        Source {
            web: server.uri(),
            repo: String::new(),
            feed: format!("{}/releases.json", server.uri()),
            cache: PathBuf::new(),
            force: true,
        }
    }

    async fn serve_latest_release(server: &MockServer, tag: &str) {
        Mock::given(method("HEAD"))
            .and(path("/releases/latest"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("Location", format!("/releases/tag/{tag}").as_str()),
            )
            .mount(server)
            .await;
        Mock::given(method("HEAD"))
            .and(path(format!("/releases/tag/{tag}")))
            .respond_with(ResponseTemplate::new(200))
            .mount(server)
            .await;
    }

    #[test]
    fn release_tag_accepts_only_stable_app_releases() {
        assert_eq!(
            release_tag("/leonardcser/smelt/releases/tag/v0.6.2").as_deref(),
            Some("v0.6.2")
        );
        assert_eq!(
            release_tag("/releases/tag/v1.10.0/").as_deref(),
            Some("v1.10.0")
        );
        for path in [
            "/leonardcser/smelt/releases",
            "/releases/tag/v0.7.0-alpha.1",
            "/releases/tag/smelt-term-v0.7.0",
            "/releases/tag/0.6.2",
            "/releases/tag/v0.6",
            "/releases/tag/vgarbage",
        ] {
            assert_eq!(release_tag(path), None, "accepted `{path}`");
        }
    }

    /// Older sessions' upgrade plugins parse this JSON from newer binaries.
    /// Only add fields; renaming or removing one breaks them silently.
    #[test]
    fn json_report_keeps_its_field_names() {
        let report = Report {
            channel: Channel::Stable,
            current: "v0.6.2".into(),
            latest: "v0.6.3".into(),
            update: true,
            auto_install: true,
            installed: Some("v0.6.3".into()),
            archive: None,
        };
        assert_eq!(
            serde_json::to_value(&report).unwrap(),
            serde_json::json!({
                "channel": "stable",
                "current": "v0.6.2",
                "latest": "v0.6.3",
                "update": true,
                "auto_install": true,
                "installed": "v0.6.3",
            })
        );
    }

    #[test]
    fn versions_compare_by_semver_precedence() {
        let newer = |a: &str, b: &str| parse_version(a).unwrap() > parse_version(b).unwrap();
        assert!(newer("v0.6.10", "0.6.9"));
        assert!(newer("0.7.0", "0.7.0-alpha.10"));
        assert!(newer("0.7.0-alpha.10", "0.7.0-alpha.9"));
        assert!(!newer("v0.6.2", "0.6.2"));
    }

    #[test]
    fn source_builds_compare_by_their_release_tag_and_never_auto_install() {
        let tagged = build(SOURCE_VERSION, Some("v0.6.2"));
        assert!(!tagged.published);
        assert_eq!(tagged.version, Version::new(0, 6, 2));

        let untagged = build(SOURCE_VERSION, None);
        assert!(untagged.version < Version::new(0, 0, 0));
    }

    #[test]
    fn linux_builds_upgrade_to_the_static_release_archive() {
        for (target, archive) in [
            ("x86_64-unknown-linux-gnu", "x86_64-unknown-linux-musl"),
            ("aarch64-unknown-linux-musl", "aarch64-unknown-linux-musl"),
            ("aarch64-apple-darwin", "aarch64-apple-darwin"),
            ("x86_64-pc-windows-msvc", "x86_64-pc-windows-msvc"),
        ] {
            assert_eq!(archive_target(target), archive);
        }
    }

    #[tokio::test]
    async fn stable_checks_and_notes_share_one_refresh_and_preserve_good_data() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let mut source = source(&server);
        source.cache = dir.path().into();
        source.force = false;
        let build = release_build("98.0.0");
        let snapshot = || releases::Cache::read(&source.cache).notes(&build.version);
        let bundled = snapshot();
        assert!(bundled["releases"].as_array().unwrap().len() >= 3);
        assert_eq!(bundled["refresh"], true);
        Mock::given(method("GET"))
            .and(path("/releases.json"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"releases":[
                    {"version":"99.0.0","date":"2026-12-15","notes":"Newest"},
                    {"version":"98.0.0","date":"2026-12-14","notes":"Installed"}
                ]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = smelt_llm::http_client();
        let (report, notes) = tokio::join!(
            check(&client, &source, &build, Channel::Stable),
            releases::refresh(&client, &source.cache, &source.feed, false)
        );
        assert_eq!(report.unwrap().latest, "v99.0.0");
        let notes = notes.notes(&build.version);
        assert_eq!(snapshot(), notes);
        assert_eq!(notes["releases"][0]["new"], true);
        assert_eq!(notes["releases"][1]["running"], true);
        assert_eq!(notes["refresh"], false);
        server.verify().await;
        server.reset().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("bad"))
            .expect(1)
            .mount(&server)
            .await;
        serve_latest_release(&server, "v99.0.1").await;
        let manual = Source {
            force: true,
            ..source.clone()
        };
        assert_eq!(
            check(&client, &manual, &build, Channel::Stable)
                .await
                .unwrap()
                .latest,
            "v99.0.1"
        );
        assert_eq!(snapshot(), notes);
    }

    #[tokio::test]
    async fn stable_check_follows_the_latest_release_redirect() {
        let server = MockServer::start().await;
        serve_latest_release(&server, "v0.6.3").await;
        let client = smelt_llm::http_client();

        let report = check(
            &client,
            &source(&server),
            &release_build("0.6.2"),
            Channel::Stable,
        )
        .await
        .unwrap();
        assert_eq!(report.latest, "v0.6.3");
        assert!(report.update);
        assert!(report.auto_install);

        let report = check(
            &client,
            &source(&server),
            &release_build("0.6.3"),
            Channel::Stable,
        )
        .await
        .unwrap();
        assert!(!report.update);
        assert!(!report.auto_install);
        assert_eq!(
            serde_json::to_value(&report).unwrap(),
            serde_json::json!({
                "channel": "stable",
                "current": "v0.6.3",
                "latest": "v0.6.3",
                "update": false,
                "auto_install": false,
            })
        );
    }

    #[tokio::test]
    async fn stable_check_reports_missing_releases_and_http_errors() {
        let server = MockServer::start().await;
        Mock::given(method("HEAD"))
            .and(path("/releases/latest"))
            .respond_with(ResponseTemplate::new(302).insert_header("Location", "/releases"))
            .mount(&server)
            .await;
        Mock::given(method("HEAD"))
            .and(path("/releases"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let client = smelt_llm::http_client();
        let error = check(
            &client,
            &source(&server),
            &release_build("0.6.2"),
            Channel::Stable,
        )
        .await
        .unwrap_err();
        assert!(error.contains("no stable smelt release"), "{error}");

        let server = MockServer::start().await;
        Mock::given(method("HEAD"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let error = check(
            &client,
            &source(&server),
            &release_build("0.6.2"),
            Channel::Stable,
        )
        .await
        .unwrap_err();
        assert!(error.contains("503"), "{error}");
    }

    #[cfg(unix)]
    mod install {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        const TARGET: &str = "x86_64-unknown-linux-musl";

        fn executable(path: &Path, contents: &str) {
            fs::write(path, contents).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }

        /// A release archive whose `smelt` prints `version_output`.
        fn release_archive(version_output: &str) -> Vec<u8> {
            release_archive_script(&format!("#!/bin/sh\necho 'smelt {version_output}'\n"))
        }

        fn release_archive_script(script: &str) -> Vec<u8> {
            let dir = tempfile::tempdir().unwrap();
            executable(&dir.path().join("smelt"), script);
            fs::write(dir.path().join("LICENSE"), "MIT").unwrap();
            let archive = dir.path().join("release.tar.gz");
            let status = Command::new("tar")
                .arg("-czf")
                .arg(&archive)
                .arg("-C")
                .arg(dir.path())
                .args(["smelt", "LICENSE"])
                .status()
                .unwrap();
            assert!(status.success());
            fs::read(archive).unwrap()
        }

        fn sha256_hex(data: &[u8]) -> String {
            use sha2::Digest;
            let digest = sha2::Sha256::digest(data);
            digest.iter().map(|byte| format!("{byte:02x}")).collect()
        }

        async fn serve_release(server: &MockServer, tag: &str, archive: &[u8], sum: &str) {
            serve_latest_release(server, tag).await;
            let asset = format!("smelt-{TARGET}.tar.gz");
            Mock::given(method("GET"))
                .and(path(format!("/releases/download/{tag}/SHA256SUMS")))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_string(format!("{sum}  {asset}\n0000  smelt-other.tar.gz\n")),
                )
                .mount(server)
                .await;
            Mock::given(method("GET"))
                .and(path(format!("/releases/download/{tag}/{asset}")))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(archive.to_vec()))
                .mount(server)
                .await;
        }

        fn staging_dirs(dir: &Path) -> Vec<PathBuf> {
            fs::read_dir(dir)
                .unwrap()
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with(".smelt-upgrade-"))
                })
                .collect()
        }

        /// A published commit of `main` updates to the newest build, whatever
        /// came to `main` after that.
        #[tokio::test]
        async fn installs_the_newest_build_of_main() {
            let dir = tempfile::tempdir().unwrap();
            let repo = dir.path().join("repo");
            fs::create_dir(&repo).unwrap();
            let git = |args: &[&str]| {
                let out = Command::new("git")
                    .current_dir(&repo)
                    .args(["-c", "user.name=test"])
                    .args(["-c", "user.email=test@example.org"])
                    .args(["-c", "commit.gpgsign=false"])
                    .args(args)
                    .output()
                    .unwrap();
                assert!(out.status.success(), "{out:?}");
                String::from_utf8(out.stdout).unwrap().trim().to_string()
            };
            let commit = |message| {
                git(&["commit", "--allow-empty", "-m", message]);
                git(&["rev-parse", "HEAD"])
            };
            git(&["init", "-b", "main"]);
            let [running, built, untested] = ["running", "built", "untested"].map(commit);

            let server = MockServer::start().await;
            let version = format!("v0.6.2-2-{}", &built[..9]);
            let archive = release_archive(&version);
            let file = format!("smelt-{TARGET}-{built}.tar.gz");
            let files = [
                (
                    "SHA256SUMS",
                    format!("{}  {file}\n", sha256_hex(&archive)).into_bytes(),
                ),
                (&*file, archive),
            ];
            for (file, data) in files {
                Mock::given(method("GET"))
                    .and(path(format!("/releases/download/unstable/{file}")))
                    .respond_with(ResponseTemplate::new(200).set_body_bytes(data))
                    .mount(&server)
                    .await;
            }
            let source = Source {
                repo: repo.to_str().unwrap().into(),
                cache: dir.path().join("cache"),
                force: false,
                ..source(&server)
            };
            let build = |sha: &str, published| Build {
                sha: Some(sha.into()),
                published,
                ..build(SOURCE_VERSION, Some("v0.6.2"))
            };
            let exe = dir.path().join("smelt");
            executable(&exe, "old");
            let upgrade = async |build: Build| {
                let options = InstallOptions {
                    channel: Channel::Unstable,
                    policy: InstallPolicy::Auto,
                    acknowledge: false,
                };
                let client = smelt_llm::http_client();
                match upgrade_inner(&client, &source, &build, &exe, options).await {
                    Ok(Outcome::Complete(report)) => report,
                    _ => panic!("the upgrade failed"),
                }
            };

            assert!(!upgrade(build(&untested, true)).await.update);
            let by_hand = upgrade(build(&running, false)).await;
            assert!(by_hand.update && by_hand.installed.is_none());
            assert_eq!(fs::read_to_string(&exe).unwrap(), "old");

            let report = upgrade(build(&running, true)).await;
            assert_eq!(report.latest, format!("main@{}", &built[..7]));
            assert_eq!(report.installed, Some(version));
            assert!(fs::read_to_string(&exe).unwrap().contains(&built[..9]));

            // The last check still holds without the network.
            drop(server);
            fs::remove_dir_all(&repo).unwrap();
            let (client, running) = (smelt_llm::http_client(), build(&running, true));
            let cached = check(&client, &source, &running, Channel::Unstable);
            assert!(cached.await.unwrap().update);
        }

        #[tokio::test]
        async fn a_lost_download_is_no_fault_of_the_build() {
            let server = MockServer::start().await;
            serve_latest_release(&server, "v0.6.3").await;
            let dir = tempfile::tempdir().unwrap();
            executable(&dir.path().join("smelt"), "old");
            let error = upgrade_in(dir.path(), &server).await.unwrap_err();
            assert!(error.contains("download failed"), "{error}");
            let archive = release_archive("v0.6.3");
            serve_release(&server, "v0.6.3", &archive, &sha256_hex(&archive)).await;
            let build = release_build("0.6.2");
            let report = upgrade_with_policy(dir.path(), &server, &build, InstallPolicy::Auto);
            assert!(report.await.unwrap().installed.is_some());
        }

        async fn upgrade_in(dir: &Path, server: &MockServer) -> Result<Report, String> {
            upgrade_with_policy(dir, server, &release_build("0.6.2"), InstallPolicy::Always).await
        }

        async fn upgrade_with_policy(
            dir: &Path,
            server: &MockServer,
            build: &Build,
            policy: InstallPolicy,
        ) -> Result<Report, String> {
            let client = smelt_llm::http_client();
            match upgrade_inner(
                &client,
                &source(server),
                build,
                &dir.join("smelt"),
                InstallOptions {
                    channel: Channel::Stable,
                    policy,
                    acknowledge: false,
                },
            )
            .await?
            {
                Outcome::Complete(report) => Ok(report),
                Outcome::Following(_) => Err("unexpected installer reply".into()),
            }
        }

        #[tokio::test]
        async fn installs_a_verified_release_atomically() {
            let server = MockServer::start().await;
            let archive = release_archive("v0.6.3");
            serve_release(&server, "v0.6.3", &archive, &sha256_hex(&archive)).await;
            let dir = tempfile::tempdir().unwrap();
            executable(&dir.path().join("smelt"), "old");

            let report = upgrade_with_policy(
                dir.path(),
                &server,
                &release_build("0.6.2"),
                InstallPolicy::Auto,
            )
            .await
            .unwrap();

            assert_eq!(report.installed.as_deref(), Some("v0.6.3"));
            let installed = fs::read_to_string(dir.path().join("smelt")).unwrap();
            assert!(installed.contains("smelt v0.6.3"), "{installed}");
            assert!(staging_dirs(dir.path()).is_empty());
            let status = status::read(&dir.path().join("smelt")).unwrap().unwrap();
            assert_eq!(status.stage, Stage::Installed);
            assert!(!status.running);
            assert_eq!(status.target.as_deref(), Some("v0.6.3"));
            assert_eq!(status.downloaded_bytes, archive.len() as u64);
            assert_eq!(status.total_bytes, Some(archive.len() as u64));
        }

        #[tokio::test]
        async fn auto_worker_rechecks_safety_before_downloading() {
            let server = MockServer::start().await;
            serve_latest_release(&server, "v0.6.3").await;
            let dir = tempfile::tempdir().unwrap();
            executable(&dir.path().join("smelt"), "old");
            let mut build = release_build("0.6.2");
            build.published = false;
            let report = upgrade_with_policy(dir.path(), &server, &build, InstallPolicy::Auto)
                .await
                .unwrap();
            assert!(report.update);
            assert!(report.installed.is_none());
            assert_eq!(fs::read_to_string(dir.path().join("smelt")).unwrap(), "old");
            let status = status::read(&dir.path().join("smelt")).unwrap().unwrap();
            assert_eq!(status.stage, Stage::Available);
            assert!(!status.running);
            assert!(server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .all(|r| r.method == "HEAD" || r.url.path() == "/releases.json"));
        }

        #[tokio::test]
        async fn failed_auto_target_survives_new_workers_until_explicit_retry() {
            let server = MockServer::start().await;
            let archive = release_archive("v0.6.3");
            serve_release(&server, "v0.6.3", &archive, &"0".repeat(64)).await;
            let dir = tempfile::tempdir().unwrap();
            executable(&dir.path().join("smelt"), "old");
            assert!(upgrade_in(dir.path(), &server)
                .await
                .unwrap_err()
                .contains("checksum mismatch"));
            let fixed = MockServer::start().await;
            serve_release(&fixed, "v0.6.3", &archive, &sha256_hex(&archive)).await;
            for _ in 0..2 {
                let report = upgrade_with_policy(
                    dir.path(),
                    &fixed,
                    &release_build("0.6.2"),
                    InstallPolicy::Auto,
                )
                .await
                .unwrap();
                assert!(report.installed.is_none());
                let status = status::read(&dir.path().join("smelt")).unwrap().unwrap();
                assert_eq!(status.stage, Stage::Available);
                assert_eq!(status.failed_target.as_deref(), Some("v0.6.3"));
            }
            assert!(fixed
                .received_requests()
                .await
                .unwrap()
                .iter()
                .all(|r| r.method == "HEAD" || r.url.path() == "/releases.json"));
            assert!(upgrade_in(dir.path(), &fixed)
                .await
                .unwrap()
                .installed
                .is_some());
            assert!(status::read(&dir.path().join("smelt"))
                .unwrap()
                .unwrap()
                .failed_target
                .is_none());
        }

        #[tokio::test]
        async fn status_write_failure_does_not_abort_verified_installation() {
            let server = MockServer::start().await;
            let dir = tempfile::tempdir().unwrap();
            let exe = dir.path().join("smelt");
            executable(&exe, "old");
            let status_path = dir.path().join(".smelt-upgrade.status.json");
            let script = format!(
                "#!/bin/sh\nrm -f '{}'\nmkdir '{}'\necho smelt v0.6.3\n",
                status_path.display(),
                status_path.display()
            );
            let archive = release_archive_script(&script);
            serve_release(&server, "v0.6.3", &archive, &sha256_hex(&archive)).await;
            let report = upgrade_in(dir.path(), &server)
                .await
                .expect("telemetry is not installation");
            assert_eq!(report.installed.as_deref(), Some("v0.6.3"));
            assert_eq!(fs::read_to_string(&exe).unwrap(), script);
        }

        #[tokio::test]
        async fn rejects_releases_that_fail_verification() {
            let good = release_archive("v0.6.3");
            // Archives embed file times, so build each one once.
            let wrong_version = release_archive("v9.9.9");
            let cases = [
                (
                    "checksum",
                    good.clone(),
                    "0".repeat(64),
                    "checksum mismatch",
                ),
                (
                    "version",
                    wrong_version.clone(),
                    sha256_hex(&wrong_version),
                    "self-check",
                ),
                (
                    "archive",
                    b"not a tarball".to_vec(),
                    sha256_hex(b"not a tarball"),
                    "extract",
                ),
            ];
            for (case, archive, sum, expected) in cases {
                let server = MockServer::start().await;
                serve_release(&server, "v0.6.3", &archive, &sum).await;
                let dir = tempfile::tempdir().unwrap();
                executable(&dir.path().join("smelt"), "old");

                let error = upgrade_in(dir.path(), &server).await.unwrap_err();

                assert!(error.contains(expected), "{case}: {error}");
                assert_eq!(fs::read_to_string(dir.path().join("smelt")).unwrap(), "old");
                assert!(staging_dirs(dir.path()).is_empty(), "{case}");
                let status = status::read(&dir.path().join("smelt")).unwrap().unwrap();
                assert_eq!(status.stage, Stage::Failed);
                assert!(!status.running);
                assert_eq!(status.error.as_deref(), Some(error.as_str()));
            }
        }

        #[tokio::test]
        async fn up_to_date_builds_do_not_download() {
            let server = MockServer::start().await;
            serve_latest_release(&server, "v0.6.2").await;
            let dir = tempfile::tempdir().unwrap();
            executable(&dir.path().join("smelt"), "old");

            let report = upgrade_in(dir.path(), &server).await.unwrap();

            assert!(!report.update);
            assert_eq!(report.installed, None);
            assert_eq!(fs::read_to_string(dir.path().join("smelt")).unwrap(), "old");
        }

        #[tokio::test]
        async fn unwritable_install_directories_fail_before_downloading() {
            let server = MockServer::start().await;
            serve_latest_release(&server, "v0.6.3").await;
            let dir = tempfile::tempdir().unwrap();
            executable(&dir.path().join("smelt"), "old");
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o555)).unwrap();
            if fs::create_dir(dir.path().join("probe")).is_ok() {
                // Running as root: permissions are not enforced.
                return;
            }

            let error = upgrade_in(dir.path(), &server).await.unwrap_err();

            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
            assert!(error.contains("cannot write to"), "{error}");
            let downloads = server
                .received_requests()
                .await
                .unwrap()
                .into_iter()
                .filter(|request| request.url.path().contains("/download/"))
                .count();
            assert_eq!(downloads, 0);
        }
    }
}
