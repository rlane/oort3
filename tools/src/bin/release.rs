#![allow(clippy::collapsible_if)]

use anyhow::{anyhow, bail, Result};
use clap::Parser as _;
use indicatif::{MultiProgress, ProgressBar};
use once_cell::sync::Lazy;
use serde::Deserialize;
use std::path::PathBuf;
use std::process::{ExitStatus, Output};
use tokio::process::Command;
use tokio_retry::strategy::ExponentialBackoff;
use tokio_retry::Retry;

const REGION: &str = "us-west1";
const WORKSPACES: &[&str] = &[".", "frontend"];
static PROGRESS: Lazy<MultiProgress> = Lazy::new(MultiProgress::new);

#[derive(clap::ValueEnum, Clone, Debug, PartialEq)]
enum Component {
    App,
    Backend,
    Compiler,
    Doc,
    Tools,
}

const ALL_COMPONENTS: &[Component] = &[
    Component::App,
    Component::Backend,
    Component::Compiler,
    Component::Doc,
    Component::Tools,
];

#[derive(clap::Parser, Debug)]
struct Arguments {
    #[clap(
        short,
        long,
        value_enum,
        value_delimiter = ',',
        default_value = "app,backend,compiler,doc,tools"
    )]
    /// Components to push.
    components: Vec<Component>,

    #[clap(short)]
    /// Skip bumping version.
    skip_version_bump: bool,

    #[clap(short = 'n')]
    /// Skip pushing.
    dry_run: bool,

    #[clap(long)]
    /// Allow pushing with uncommitted changes or on a non-master branch.
    skip_git_checks: bool,

    #[clap(long)]
    skip_github: bool,

    #[clap(long)]
    skip_discord: bool,

    #[clap(long)]
    skip_components_check: bool,

    #[clap(long, default_value = "oort-319301")]
    project: String,

    #[clap(long)]
    no_secrets: bool,

    #[clap(long)]
    /// Skip pre-checking dependencies.
    skip_dependency_checks: bool,
}

#[derive(Deserialize, Clone, Default)]
struct Secrets {
    oort_envelope_secret: Option<String>,
    oort_code_encryption_secret: Option<String>,
    discord_changelog_webhook: Option<String>,
    discord_telemetry_webhook: Option<String>,
    discord_leaderboard_webhook: Option<String>,
    discord_tournament_webhook: Option<String>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("release=info"))
        .init();

    let start_time = std::time::Instant::now();

    let args = Arguments::parse();
    let dry_run = args.dry_run;

    if !args.skip_dependency_checks {
        pre_check_dependencies(&args).await?;
    }

    let mut secrets: Secrets = Secrets::default();
    if !args.no_secrets && std::fs::metadata(".secrets/secrets.toml").is_ok() {
        secrets = toml::from_str(&std::fs::read_to_string(".secrets/secrets.toml")?)?;
        unsafe {
            std::env::set_var(
                "OORT_ENVELOPE_SECRET",
                secrets.oort_envelope_secret.clone().unwrap_or_default(),
            );
        }
    }

    unsafe {
        std::env::set_var("DOCKER_BUILDKIT", "1");
    }

    if !args.skip_git_checks {
        sync_cmd_ok(&["git", "diff", "HEAD", "--quiet"])
            .await
            .map_err(|_| anyhow!("Uncommitted changes, halting release"))?;
    }

    if !dry_run && !args.skip_github && !args.skip_git_checks {
        sync_cmd_ok(&["git", "fetch"]).await?;
    }

    let mut version = "unknown".to_string();
    let mut changelog = "unknown".to_string();
    let bump_version = !args.skip_version_bump;
    if bump_version {
        if args.components != ALL_COMPONENTS && !args.skip_components_check {
            bail!("Attempted to bump version without pushing all components");
        }

        if sync_cmd_ok(&["git", "rev-parse", "--abbrev-ref", "HEAD"])
            .await?
            .stdout_string()
            .trim()
            != "master"
            && !args.skip_git_checks
        {
            bail!("Not on master branch, halting release");
        }

        changelog = sync_cmd_ok(&["sed", "/^#/Q", "CHANGELOG.md"])
            .await?
            .stdout_string();
        if changelog.is_empty() {
            bail!("Changelog empty, halting release");
        }

        println!("Changelog:\n{}", changelog.trim());

        cmd_argv(&[
            "cargo",
            "workspaces",
            "version",
            "--all",
            "--force=*",
            "--no-git-commit",
            "--yes",
        ])
        .current_dir("frontend")
        .status()
        .await?
        .check_success()?;

        version = {
            let manifest = std::fs::read_to_string("frontend/app/Cargo.toml")?;
            let manifest = manifest.parse::<toml::Table>()?;
            manifest["package"]["version"]
                .as_str()
                .ok_or_else(|| anyhow!("Failed to find version"))?
                .to_string()
        };
        log::info!("Version {}", version);

        for workspace in WORKSPACES {
            sync_cmd_ok(&[
                "cargo",
                "workspaces",
                "--manifest-path",
                &format!("{workspace}/Cargo.toml"),
                "version",
                "--all",
                "--force=*",
                "--no-git-commit",
                "--yes",
                "custom",
                &version,
            ])
            .await?;
        }

        for workspace in WORKSPACES {
            sync_cmd_ok(&[
                "cargo",
                "update",
                "--manifest-path",
                &format!("{workspace}/Cargo.toml"),
                "--workspace",
            ])
            .await?;
        }

        for workspace in WORKSPACES {
            sync_cmd_ok(&[
                "cargo",
                "verify-project",
                "--manifest-path",
                &format!("{workspace}/Cargo.toml"),
                "--frozen",
                "--locked",
            ])
            .await?;
        }

        let previous_changelog_contents =
            std::str::from_utf8(&std::fs::read("CHANGELOG.md")?)?.to_owned();
        let date = chrono::Local::now().format("%Y-%m-%d").to_string();
        std::fs::write(
            "CHANGELOG.md",
            format!("### {version} - {date}\n\n{previous_changelog_contents}"),
        )?;

        sync_cmd_ok(&[
            "git",
            "commit",
            "-n",
            "-a",
            "-m",
            &format!("bump version to {version}"),
        ])
        .await?;

        sync_cmd_ok(&["git", "tag", &format!("v{version}")]).await?;
    }

    if args.components.contains(&Component::App) {
        let backend_url = sync_cmd_ok(&[
            "gcloud",
            "--project",
            &args.project,
            "run",
            "services",
            "describe",
            "oort-backend-service",
            "--format=value(status.url)",
        ])
        .await?
        .stdout_string();
        unsafe {
            std::env::set_var("BACKEND_URL", &backend_url);
        }
    }

    let mut compiler_url = String::new();
    if args.components.contains(&Component::App) || args.components.contains(&Component::Backend) {
        compiler_url = sync_cmd_ok(&[
            "gcloud",
            "--project",
            &args.project,
            "run",
            "services",
            "describe",
            "oort-compiler-service",
            "--format=value(status.url)",
        ])
        .await?
        .stdout_string();
    }

    let mut tasks = tokio::task::JoinSet::new();

    if args.components.contains(&Component::App) {
        let project: String = args.project.to_string();
        unsafe { std::env::set_var("COMPILER_URL", &compiler_url); }

        tasks.spawn(Retry::spawn(retry_strategy(), move || {
            let project = project.clone();
            async move {
                let progress = create_progress_bar("frontend");

                progress.set_message("prebuild (app)");
                sync_cmd_ok(&[
                    "cargo",
                    "build",
                    "--target=wasm32-unknown-unknown",
                    "--manifest-path",
                    "frontend/app/Cargo.toml",
                    "--release",
                    "--bin",
                    "app",
                    "--bin",
                    "oort_simulation_worker",
                ])
                .await?;

                progress.set_message("prebuild (analyzer)");
                sync_cmd_ok(&[
                    "cargo",
                    "build",
                    "--target=wasm32-unknown-unknown",
                    "--manifest-path",
                    "frontend/analyzer_worker/Cargo.toml",
                    "--release",
                    "--bin",
                    "oort_analyzer_worker",
                ])
                .await?;

                progress.set_message("running trunk");
                if std::fs::metadata("frontend/app/dist").is_ok() {
                    std::fs::remove_dir_all("frontend/app/dist")?;
                }
                sync_cmd_in_dir_ok(
                    "frontend/app",
                    &[
                        "trunk",
                        "build",
                        "--release",
                        "--dist",
                        "dist",
                        "index.html",
                    ],
                )
                .await?;

                let du_output = sync_cmd_ok(&["du", "-sh", "frontend/app/dist"])
                    .await?
                    .stdout_string();
                PROGRESS.suspend(|| {
                    log::info!(
                        "Output size: {}",
                        du_output.split_whitespace().next().unwrap_or_default()
                    )
                });

                if !dry_run {
                    progress.set_message("deploying");
                    sync_cmd_ok(&[
                        "sh",
                        "-c",
                        &format!(r#"cd firebase && eval "$(fnm env)" && fnm use && npx firebase --project {project} deploy"#),
                    ])
                    .await?;
                }

                progress.finish_with_message("done");
                anyhow::Ok(())
        }}));
    }

    if args.components.contains(&Component::Compiler) {
        let secrets = secrets.clone();
        let project = args.project.clone();
        tasks.spawn(Retry::spawn(retry_strategy(), move || {
            let secrets = secrets.clone();
            let project = project.clone();
            async move {
                let progress = create_progress_bar("compiler");

                progress.set_message("building");
                sync_cmd_ok(&[
                    "docker",
                    "build",
                    "-f",
                    "services/compiler/Dockerfile",
                    "--tag",
                    "oort_compiler_service",
                    "--build-arg",
                    &format!(
                        "OORT_CODE_ENCRYPTION_SECRET={}",
                        secrets.oort_code_encryption_secret.unwrap_or_default()
                    ),
                    ".",
                ])
                .await?;

                if !dry_run {
                    let container_image = format!(
                        "{REGION}-docker.pkg.dev/{project}/services/oort_compiler_service"
                    );

                    progress.set_message("tagging");
                    sync_cmd_ok(&[
                        "docker",
                        "tag",
                        "oort_compiler_service:latest",
                        &container_image,
                    ])
                    .await?;

                    progress.set_message("pushing image");
                    sync_cmd_ok(&["docker", "push", &container_image]).await?;

                    progress.set_message("deploying to Cloud Run");
                    sync_cmd_ok(&[
                        "gcloud",
                        "--project",
                        &project,
                        "run",
                        "deploy",
                        "oort-compiler-service",
                        "--image",
                        &container_image,
                        "--allow-unauthenticated",
                        "--region", REGION,
                        "--execution-environment=gen2",
                        "--cpu=2",
                        "--memory=2G",
                        "--timeout=20s",
                        "--concurrency=1",
                        "--max-instances=10",
                        &format!("--service-account=oort-compiler-service@{project}.iam.gserviceaccount.com"),
                    ])
                    .await?;
                }

                progress.finish_with_message("done");
                Ok(())
            }
        }));
    }

    if args.components.contains(&Component::Backend) {
        let secrets = secrets.clone();
        let project = args.project.clone();
        let compiler_url = compiler_url.clone();
        tasks.spawn(Retry::spawn(retry_strategy(), move || {
            let secrets = secrets.clone();
            let project = project.clone();
            let compiler_url = compiler_url.clone();
            async move {
                let progress = create_progress_bar("backend");

                progress.set_message("building");
                sync_cmd_ok(&[
                    "docker",
                    "build",
                    "-f",
                    "services/backend/Dockerfile",
                    "--tag",
                    "oort_backend_service",
                    "--build-arg",
                    &format!(
                        "PROJECT_ID={project}",
                    ),
                    "--build-arg",
                    &format!(
                        "OORT_CODE_ENCRYPTION_SECRET={}",
                        secrets.oort_code_encryption_secret.unwrap_or_default()
                    ),
                    "--build-arg",
                    &format!(
                        "OORT_ENVELOPE_SECRET={}",
                        secrets.oort_envelope_secret.unwrap_or_default()
                    ),
                    "--build-arg",
                    &format!(
                        "DISCORD_TELEMETRY_WEBHOOK={}",
                        secrets.discord_telemetry_webhook.unwrap_or_default()
                    ),
                    "--build-arg",
                    &format!(
                        "DISCORD_LEADERBOARD_WEBHOOK={}",
                        secrets.discord_leaderboard_webhook.unwrap_or_default()
                    ),
                    ".",
                ])
                .await?;

                if !dry_run {
                    let container_image = format!(
                        "{REGION}-docker.pkg.dev/{project}/services/oort_backend_service"
                    );

                    progress.set_message("tagging");
                    sync_cmd_ok(&[
                        "docker",
                        "tag",
                        "oort_backend_service:latest",
                        &container_image,
                    ])
                    .await?;

                    progress.set_message("pushing image");
                    sync_cmd_ok(&["docker", "push", &container_image]).await?;

                    progress.set_message("deploying service");
                    sync_cmd_ok(&[
                        "gcloud",
                        "--project",
                        &project,
                        "run",
                        "deploy",
                        "oort-backend-service",
                        "--image",
                        &container_image,
                        "--allow-unauthenticated",
                        "--region",
                        REGION,
                        "--cpu=1",
                        "--memory=1G",
                        "--timeout=20s",
                        "--concurrency=10",
                        "--max-instances=1",
                        &format!("--service-account=oort-backend-service@{project}.iam.gserviceaccount.com"),
                        &format!("--set-env-vars=PROJECT_ID={project}"),
                    ])
                    .await?;

                    progress.set_message("deploying jobs (rescore)");

                    let _ = sync_cmd(&["gcloud", "--project", &project,
                        "run", "jobs", "delete", "--quiet", "oort-rescore-job",]).await;
                    sync_cmd_ok(&["gcloud", "--project", &project,
                        "run", "jobs", "create", "oort-rescore-job",
                        "--image", &container_image,
                        "--args", "oort_backend_service,rescore",
                        "--region", REGION,
                        "--cpu=2",
                        "--memory=1G",
                        "--task-timeout=120m",
                        &format!("--service-account=oort-backend-service@{project}.iam.gserviceaccount.com"),
                        &format!("--set-env-vars=PROJECT_ID={project},COMPILER_URL={compiler_url}"),
                    ]).await?;
                    let _ = sync_cmd(&["gcloud", "--project", &project,
                        "scheduler", "jobs", "delete", "--quiet", "oort-rescore-scheduler",]).await;
                    sync_cmd_ok(&["gcloud", "--project", &project,
                        "scheduler", "jobs", "create", "http", "oort-rescore-scheduler",
                        "--location", REGION,
                        "--schedule", "5 8 * * *",
                        "--http-method=POST",
                        "--uri", &format!("https://{REGION}-run.googleapis.com/apis/run.googleapis.com/v1/namespaces/{project}/jobs/oort-rescore-job:run"),
                        "--oauth-service-account-email", &format!("oort-backend-service@{project}.iam.gserviceaccount.com")]).await?;

                    progress.set_message("deploying jobs (tournament)");

                    let scenarios = &["fighter_duel", "mini_fleet"];
                    let tournament_args = format!("run-multiple,{},--post-to-discord", scenarios.join(","));

                    let _ = sync_cmd(&["gcloud", "--project", &project,
                        "run", "jobs", "delete", "--quiet", "oort-tournament-job",]).await;
                    sync_cmd_ok(&["gcloud", "--project", &project,
                        "run", "jobs", "create", "oort-tournament-job",
                        "--image", &container_image,
                        "--command", "tournament",
                        "--args", &tournament_args,
                        "--region", REGION,
                        "--cpu=8",
                        "--memory=8G",
                        "--task-timeout=120m",
                        &format!("--service-account=oort-backend-service@{project}.iam.gserviceaccount.com"),
                        &format!("--set-env-vars=RUST_LOG=info,PROJECT_ID={project},DISCORD_TOURNAMENT_WEBHOOK={}", secrets.discord_tournament_webhook.clone().unwrap_or_default()),
                    ]).await?;
                    let _ = sync_cmd(&["gcloud", "--project", &project,
                        "scheduler", "jobs", "delete", "--quiet", "oort-tournament-scheduler",]).await;
                    sync_cmd_ok(&["gcloud", "--project", &project,
                        "scheduler", "jobs", "create", "http", "oort-tournament-scheduler",
                        "--location", REGION,
                        "--schedule", "5 22 * * *",
                        "--time-zone", "America/Los_Angeles",
                        "--http-method=POST",
                        "--uri", &format!("https://{REGION}-run.googleapis.com/apis/run.googleapis.com/v1/namespaces/{project}/jobs/oort-tournament-job:run"),
                        "--oauth-service-account-email", &format!("oort-backend-service@{project}.iam.gserviceaccount.com")]).await?;
                }

                progress.finish_with_message("done");
                Ok(())
            }
        }));
    }

    if args.components.contains(&Component::Tools) {
        tasks.spawn(async move {
            #[cfg(target_family = "unix")]
            use std::os::unix::fs::MetadataExt;
            use std::path::PathBuf;

            let progress = create_progress_bar("tools");

            progress.set_message("building");
            sync_cmd_ok(&["cargo", "build", "--bins"]).await?;

            std::fs::create_dir_all("scratch/tools")?;

            for entry in std::fs::read_dir("target/debug")? {
                let entry = entry?;
                if entry.metadata()?.is_file() {
                    #[cfg(target_family = "unix")]
                    if entry.metadata()?.mode() & 1 == 0 {
                        continue;
                    }
                    let dst: PathBuf = [
                        std::ffi::OsStr::new("scratch/tools"),
                        entry.path().file_name().unwrap(),
                    ]
                    .iter()
                    .collect();
                    std::fs::copy(entry.path(), dst)?;
                }
            }

            progress.finish_with_message("done");
            Ok(())
        });
    }

    let mut failed = false;
    while let Some(res) = tasks.join_next().await {
        let res = res.map_err(anyhow::Error::msg).and_then(|x| x);
        if let Err(e) = &res {
            PROGRESS.suspend(|| log::error!("Task failed: {}", e));
            failed = true;
        }
    }
    if failed {
        bail!("Release task failed");
    }

    if args.components.contains(&Component::Doc) {
        log::info!("Building docs");
        sync_cmd_ok(&["cargo", "doc", "-p", "oort_api"]).await?;

        if !dry_run && bump_version {
            log::info!("Publishing docs");
            sync_cmd_ok(&["cargo", "publish", "-p", "oort_api"]).await?;
        }
    }

    if !dry_run && !args.skip_github && !args.skip_git_checks {
        log::info!("Pushing to github");
        sync_cmd_ok(&["git", "push"]).await?;
    }

    if bump_version && !dry_run && !args.skip_discord {
        log::info!("Sending Discord message");
        let mut map = std::collections::HashMap::new();
        map.insert(
            "content",
            format!("Released version {version}:\n{changelog}"),
        );
        let client = reqwest::Client::new();
        if let Some(url) = secrets.discord_changelog_webhook {
            let response = client.post(url).json(&map).send().await?;
            response.error_for_status()?;
        }
    }

    let end_time = std::time::Instant::now();
    log::info!("Finished in {:?}", end_time - start_time);
    if args.components.contains(&Component::App) {
        log::info!("Oort should be running at https://{}.web.app", args.project);
    }
    Ok(())
}

trait ExtendedOutput {
    fn stdout_string(&self) -> String;
    fn stderr_string(&self) -> String;
}

impl ExtendedOutput for Output {
    fn stdout_string(&self) -> String {
        std::str::from_utf8(&self.stdout)
            .expect("invalid utf8")
            .to_string()
    }

    fn stderr_string(&self) -> String {
        std::str::from_utf8(&self.stderr)
            .expect("invalid utf8")
            .to_string()
    }
}

trait ExtendedExitStatus {
    fn check_success(&self) -> Result<&Self>;
}

impl ExtendedExitStatus for ExitStatus {
    fn check_success(&self) -> Result<&Self> {
        if !self.success() {
            bail!("Command failed with status {}", self);
        }
        Ok(self)
    }
}

fn cmd_argv(argv: &[&str]) -> Command {
    PROGRESS.suspend(|| log::info!("Executing {:?}", shell_words::join(argv)));
    let mut cmd = Command::new("nice");
    cmd.kill_on_drop(true);
    cmd.args(argv);
    cmd
}

async fn sync_cmd(argv: &[&str]) -> Result<Output> {
    let result = cmd_argv(argv).output().await;
    if let Ok(output) = &result {
        if log::log_enabled!(log::Level::Debug) {
            if !output.stdout.is_empty() {
                PROGRESS.suspend(|| log::debug!("stdout:\n{}", output.stdout_string()));
            }
            if !output.stderr.is_empty() {
                PROGRESS.suspend(|| log::debug!("stderr:\n{}", output.stderr_string()));
            }
        }
    }
    result.map_err(anyhow::Error::msg)
}

async fn sync_cmd_ok(argv: &[&str]) -> Result<Output> {
    let output = sync_cmd(argv).await?;
    if !output.status.success() {
        log::error!(
            "Command {:?} failed with status {}.\nstderr:\n{}",
            argv,
            output.status,
            output.stderr_string(),
        );
        bail!("Command {:?} failed", argv);
    }
    Ok(output)
}

async fn sync_cmd_in_dir(dir: &str, argv: &[&str]) -> Result<Output> {
    PROGRESS.suspend(|| log::info!("Executing {:?} in {:?}", shell_words::join(argv), dir));
    let mut cmd = Command::new("nice");
    cmd.kill_on_drop(true);
    cmd.args(argv);
    cmd.current_dir(dir);
    let result = cmd.output().await;
    if let Ok(output) = &result {
        if log::log_enabled!(log::Level::Debug) {
            if !output.stdout.is_empty() {
                PROGRESS.suspend(|| log::debug!("stdout:\n{}", output.stdout_string()));
            }
            if !output.stderr.is_empty() {
                PROGRESS.suspend(|| log::debug!("stderr:\n{}", output.stderr_string()));
            }
        }
    }
    result.map_err(anyhow::Error::msg)
}

async fn sync_cmd_in_dir_ok(dir: &str, argv: &[&str]) -> Result<Output> {
    let output = sync_cmd_in_dir(dir, argv).await?;
    if !output.status.success() {
        log::error!(
            "Command {:?} in {:?} failed with status {}.\nstderr:\n{}",
            argv,
            dir,
            output.status,
            output.stderr_string(),
        );
        bail!("Command {:?} in {:?} failed", argv, dir);
    }
    Ok(output)
}

fn create_progress_bar(prefix: &'static str) -> ProgressBar {
    let progress = PROGRESS.add(ProgressBar::new_spinner());
    progress.enable_steady_tick(std::time::Duration::from_millis(66));
    progress.set_prefix(prefix);
    progress.set_message("starting");
    progress.set_style(
        progress
            .style()
            .template("[{elapsed_precise}] {prefix}: {msg} {spinner}")
            .unwrap(),
    );
    progress
}

fn retry_strategy() -> std::iter::Take<ExponentialBackoff> {
    ExponentialBackoff::from_millis(1000).take(3)
}

fn install_hint(bin: &str) -> &'static str {
    match bin {
        "trunk" => " (install with: cargo install trunk)",
        "fnm" => " (install with: cargo install fnm)",
        "cargo-workspaces" => " (install with: cargo install cargo-workspaces)",
        "docker" => " (install Docker: https://docs.docker.com/engine/install/)",
        "gcloud" => " (install Google Cloud SDK: https://cloud.google.com/sdk/docs/install)",
        "npm" | "npx" => " (install Node.js / npm: https://nodejs.org/)",
        _ => "",
    }
}

async fn check_command_exists(bin: &'static str, arg: &'static str) -> Result<(), String> {
    match Command::new(bin).arg(arg).output().await {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => Err(format!(
            "'{bin}' is installed but '{bin} {arg}' exited with status {}",
            output.status
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Err(format!("'{bin}' was not found in PATH{}", install_hint(bin)))
        }
        Err(e) => Err(format!("failed to execute '{bin}': {e}")),
    }
}

async fn check_cargo_workspaces() -> Result<(), String> {
    match Command::new("cargo")
        .args(["workspaces", "--version"])
        .output()
        .await
    {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.contains("no such subcommand") {
                Err("'cargo-workspaces' is not installed (install with: cargo install cargo-workspaces)".to_string())
            } else {
                Err(format!("'cargo workspaces --version' failed: {}", stderr.trim()))
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Err("'cargo' was not found in PATH".to_string())
        }
        Err(e) => Err(format!("failed to execute 'cargo workspaces': {e}")),
    }
}

async fn check_fnm_and_node() -> Result<(), String> {
    match Command::new("fnm").arg("--version").output().await {
        Ok(output) if output.status.success() => (),
        Ok(output) => return Err(format!("'fnm --version' failed with status {}", output.status)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("'fnm' was not found in PATH{}", install_hint("fnm")));
        }
        Err(e) => return Err(format!("failed to execute 'fnm': {e}")),
    }

    if let Ok(required_version) = std::fs::read_to_string("firebase/.node-version") {
        let required_version = required_version.trim();
        if !required_version.is_empty() {
            let list_output = Command::new("fnm")
                .arg("list")
                .output()
                .await
                .map_err(|e| format!("failed to run 'fnm list': {e}"))?;
            let list_str = String::from_utf8_lossy(&list_output.stdout);
            if !list_str.contains(required_version) {
                return Err(format!(
                    "Node version '{required_version}' (specified in firebase/.node-version) is not installed in fnm (run `fnm install {required_version}`)"
                ));
            }
        }
    }

    Ok(())
}

async fn check_wasm_target() -> Result<(), String> {
    if let Ok(output) = Command::new("rustup")
        .args(["target", "list", "--installed"])
        .output()
        .await
    {
        if output.status.success() {
            let targets = String::from_utf8_lossy(&output.stdout);
            if !targets.lines().any(|l| l.trim() == "wasm32-unknown-unknown") {
                return Err("Rust target 'wasm32-unknown-unknown' is not installed (run `rustup target add wasm32-unknown-unknown`)".to_string());
            }
        }
    }
    Ok(())
}

fn has_docker_config_auth() -> bool {
    let config_path = std::env::var("DOCKER_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_default();
            PathBuf::from(home).join(".docker")
        })
        .join("config.json");

    if let Ok(content) = std::fs::read_to_string(&config_path) {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&content) {
            let has_auths = val
                .get("auths")
                .and_then(|v| v.as_object())
                .is_some_and(|o| !o.is_empty());
            let has_cred_helpers = val
                .get("credHelpers")
                .and_then(|v| v.as_object())
                .is_some_and(|o| !o.is_empty());
            let has_creds_store = val
                .get("credsStore")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.is_empty());
            return has_auths || has_cred_helpers || has_creds_store;
        }
    }
    false
}

async fn check_docker() -> Result<(), String> {
    match Command::new("docker").arg("--version").output().await {
        Ok(output) if output.status.success() => (),
        Ok(output) => return Err(format!("'docker --version' failed with status {}", output.status)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("'docker' was not found in PATH{}", install_hint("docker")));
        }
        Err(e) => return Err(format!("failed to execute 'docker': {e}")),
    }

    let info_output = match Command::new("docker").arg("info").output().await {
        Ok(output) => output,
        Err(e) => return Err(format!("failed to execute 'docker info': {e}")),
    };

    if !info_output.status.success() {
        return Err(
            "Docker daemon is not running or current user does not have permission (run `docker info` to troubleshoot)"
                .to_string(),
        );
    }

    let info_stdout = String::from_utf8_lossy(&info_output.stdout);
    let username_found = info_stdout
        .lines()
        .any(|line| line.trim().starts_with("Username:"));

    if !username_found && !has_docker_config_auth() {
        return Err("docker is not logged in (run `docker login`)".to_string());
    }

    Ok(())
}

async fn check_docker_registry(registry: String) -> Result<(), String> {
    let config_path = std::env::var("DOCKER_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_default();
            PathBuf::from(home).join(".docker")
        })
        .join("config.json");

    let content = match std::fs::read_to_string(&config_path) {
        Ok(c) => c,
        Err(_) => {
            return Err(format!(
                "docker is not logged in to '{registry}' (run `gcloud auth configure-docker {registry}`)"
            ));
        }
    };

    let val: serde_json::Value = match serde_json::from_str(&content) {
        Ok(v) => v,
        Err(_) => {
            return Err(format!(
                "docker config '{:?}' is invalid JSON (run `gcloud auth configure-docker {registry}`)",
                config_path
            ));
        }
    };

    // 1. Check direct auths in config.json
    if let Some(auths) = val.get("auths").and_then(|v| v.as_object()) {
        if auths.keys().any(|k| {
            k == &registry
                || k == &format!("https://{registry}")
                || k.strip_prefix("https://").is_some_and(|rest| rest.starts_with(&registry))
        }) {
            return Ok(());
        }
    }

    // 2. Check credHelpers (e.g. gcloud)
    if let Some(helpers) = val.get("credHelpers").and_then(|v| v.as_object()) {
        let helper = helpers.iter().find_map(|(k, v)| {
            if k == &registry
                || k == &format!("https://{registry}")
                || k.strip_prefix("https://").is_some_and(|rest| rest.starts_with(&registry))
            {
                v.as_str()
            } else {
                None
            }
        });

        if let Some(helper_name) = helper {
            let helper_bin = format!("docker-credential-{helper_name}");
            let mut cmd = Command::new(&helper_bin);
            cmd.arg("get");
            cmd.stdin(std::process::Stdio::piped());
            cmd.stdout(std::process::Stdio::piped());
            cmd.stderr(std::process::Stdio::piped());

            let mut child = match cmd.spawn() {
                Ok(child) => child,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(format!(
                        "docker credential helper '{helper_bin}' for registry '{registry}' was not found in PATH"
                    ));
                }
                Err(e) => {
                    return Err(format!(
                        "failed to spawn docker credential helper '{helper_bin}': {e}"
                    ));
                }
            };

            use tokio::io::AsyncWriteExt;
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(format!("https://{registry}\n").as_bytes()).await;
            }

            let output = child
                .wait_with_output()
                .await
                .map_err(|e| format!("failed to wait on '{helper_bin}': {e}"))?;

            if output.status.success() {
                if let Ok(res) = serde_json::from_slice::<serde_json::Value>(&output.stdout) {
                    if res.get("Secret").and_then(|s| s.as_str()).is_some_and(|s| !s.is_empty()) {
                        return Ok(());
                    }
                }
            }

            return Err(format!(
                "docker credential helper '{helper_bin}' failed for '{registry}' (check `gcloud auth login` or re-run `gcloud auth configure-docker {registry}`)"
            ));
        }
    }

    // 3. Check global credsStore
    if let Some(store) = val.get("credsStore").and_then(|v| v.as_str()) {
        let helper_bin = format!("docker-credential-{store}");
        let mut cmd = Command::new(&helper_bin);
        cmd.arg("get");
        cmd.stdin(std::process::Stdio::piped());
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());

        if let Ok(mut child) = cmd.spawn() {
            use tokio::io::AsyncWriteExt;
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(format!("https://{registry}\n").as_bytes()).await;
            }
            if let Ok(output) = child.wait_with_output().await {
                if output.status.success() {
                    if let Ok(res) = serde_json::from_slice::<serde_json::Value>(&output.stdout) {
                        if res.get("Secret").and_then(|s| s.as_str()).is_some_and(|s| !s.is_empty()) {
                            return Ok(());
                        }
                    }
                }
            }
        }
    }

    Err(format!(
        "docker is not logged in to '{registry}' (run `gcloud auth configure-docker {registry}`)"
    ))
}

async fn check_gcloud() -> Result<(), String> {
    match Command::new("gcloud").arg("--version").output().await {
        Ok(output) if output.status.success() => (),
        Ok(output) => return Err(format!("'gcloud --version' failed with status {}", output.status)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("'gcloud' was not found in PATH{}", install_hint("gcloud")));
        }
        Err(e) => return Err(format!("failed to execute 'gcloud': {e}")),
    }

    let auth_output = Command::new("gcloud")
        .args(["auth", "list", "--filter=status:ACTIVE", "--format=value(account)"])
        .output()
        .await
        .map_err(|e| format!("failed to check gcloud auth list: {e}"))?;

    let account = String::from_utf8_lossy(&auth_output.stdout).trim().to_string();
    if !auth_output.status.success() || account.is_empty() {
        return Err("gcloud is not logged in (run `gcloud auth login`)".to_string());
    }

    let token_output = Command::new("gcloud")
        .args(["auth", "print-access-token"])
        .output()
        .await
        .map_err(|e| format!("failed to verify gcloud token: {e}"))?;

    if !token_output.status.success() {
        return Err(format!(
            "gcloud credentials for active account '{account}' are invalid or expired (run `gcloud auth login`)"
        ));
    }

    Ok(())
}

async fn check_firebase() -> Result<(), String> {
    let output = Command::new("sh")
        .args([
            "-c",
            r#"cd firebase && eval "$(fnm env)" && fnm use && npx firebase login:list"#,
        ])
        .output()
        .await;

    if let Ok(output) = output {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let combined = format!("{stdout}\n{stderr}");
        if output.status.success()
            && !combined.contains("No authorized accounts")
            && (combined.contains("Logged in as") || combined.contains('@'))
        {
            return Ok(());
        }
    }

    Err(
        "firebase is not logged in (run `cd firebase && eval \"$(fnm env)\" && fnm use && npx firebase login`)"
            .to_string(),
    )
}

async fn check_cargo_publish() -> Result<(), String> {
    if std::env::var("CARGO_REGISTRY_TOKEN").is_ok_and(|t| !t.trim().is_empty()) {
        return Ok(());
    }

    let cargo_home = std::env::var("CARGO_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_default();
            PathBuf::from(home).join(".cargo")
        });

    let config_files = [
        cargo_home.join("credentials.toml"),
        cargo_home.join("credentials"),
        cargo_home.join("config.toml"),
        cargo_home.join("config"),
        PathBuf::from(".cargo/config.toml"),
        PathBuf::from(".cargo/config"),
    ];

    for path in &config_files {
        if let Ok(content) = std::fs::read_to_string(path) {
            if let Ok(table) = toml::from_str::<toml::Table>(&content) {
                // Check [registry] token = "..."
                if table
                    .get("registry")
                    .and_then(|r| r.get("token"))
                    .and_then(|t| t.as_str())
                    .is_some_and(|s| !s.trim().is_empty())
                {
                    return Ok(());
                }
                // Check [registries.crates-io] token = "..."
                if table
                    .get("registries")
                    .and_then(|r| r.get("crates-io"))
                    .and_then(|c| c.get("token"))
                    .and_then(|t| t.as_str())
                    .is_some_and(|s| !s.trim().is_empty())
                {
                    return Ok(());
                }
            }
        }
    }

    Err(
        "cargo is not logged in to crates.io (run `cargo login` or set CARGO_REGISTRY_TOKEN)"
            .to_string(),
    )
}

async fn pre_check_dependencies(args: &Arguments) -> Result<()> {
    log::info!("Pre-checking dependencies...");
    let mut tasks = tokio::task::JoinSet::new();

    let check_app = args.components.contains(&Component::App);
    let check_backend = args.components.contains(&Component::Backend);
    let check_compiler = args.components.contains(&Component::Compiler);
    let bump_version = !args.skip_version_bump;

    // Common tools
    tasks.spawn(async { check_command_exists("git", "--version").await });
    tasks.spawn(async { check_command_exists("cargo", "--version").await });
    tasks.spawn(async { check_command_exists("nice", "--version").await });

    // Version bump tools
    if bump_version {
        tasks.spawn(async { check_cargo_workspaces().await });
        tasks.spawn(async { check_command_exists("sed", "--version").await });
    }

    // App dependencies
    if check_app {
        tasks.spawn(async { check_command_exists("trunk", "--version").await });
        tasks.spawn(async { check_fnm_and_node().await });
        tasks.spawn(async { check_command_exists("npm", "--version").await });
        tasks.spawn(async { check_command_exists("npx", "--version").await });
        tasks.spawn(async { check_command_exists("du", "--version").await });
        tasks.spawn(async { check_wasm_target().await });
        tasks.spawn(async { check_firebase().await });
    }

    // Docker dependencies (Backend and Compiler)
    if check_backend || check_compiler {
        tasks.spawn(async { check_docker().await });
        tasks.spawn(async { check_docker_registry(format!("{REGION}-docker.pkg.dev")).await });
    }

    // Google Cloud dependencies (App, Backend, Compiler)
    if check_app || check_backend || check_compiler {
        tasks.spawn(async { check_gcloud().await });
    }

    // Doc / crates.io dependencies
    if args.components.contains(&Component::Doc) && bump_version {
        tasks.spawn(async { check_cargo_publish().await });
    }

    let mut errors = Vec::new();
    while let Some(res) = tasks.join_next().await {
        match res {
            Ok(Err(e)) => errors.push(e),
            Err(e) => errors.push(format!("check task failed: {e}")),
            Ok(Ok(())) => (),
        }
    }

    if !errors.is_empty() {
        errors.sort();
        for err in &errors {
            log::error!("Dependency check failed: {err}");
        }
        bail!(
            "Missing dependencies or authentication:\n  - {}\nPlease resolve the issues above or pass --skip-dependency-checks to bypass.",
            errors.join("\n  - ")
        );
    }

    log::info!("All dependency pre-checks passed");
    Ok(())
}
