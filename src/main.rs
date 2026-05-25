use std::{
    env,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::Command as ProcessCommand,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand};
use reqwest::{StatusCode, Url, blocking::Client, redirect::Policy};

const DISCORD_DOWNLOAD_API: &str = "https://discord.com/api/download?platform=linux&format=deb";
const USER_AGENT: &str = concat!("discord-deb-updater/", env!("CARGO_PKG_VERSION"));

#[derive(Debug, Parser)]
#[command(version, about = "Install and update Discord's official deb package")]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    #[arg(short, long, global = true, help = "Pass -y to apt install")]
    yes: bool,

    #[arg(
        long,
        global = true,
        help = "Print the planned install command without changing the system"
    )]
    dry_run: bool,

    #[arg(
        long,
        global = true,
        default_value = DISCORD_DOWNLOAD_API,
        help = "Discord deb download endpoint"
    )]
    source_url: String,
}

#[derive(Debug, Subcommand)]
enum Commands {
    #[command(about = "Show installed and latest Discord versions")]
    Status,
    #[command(about = "Download the latest Discord deb without installing it")]
    Download {
        #[arg(short, long, help = "Output path, defaults to ./discord-<version>.deb")]
        output: Option<PathBuf>,
    },
    #[command(about = "Install Discord if missing, or update it if outdated")]
    Install {
        #[arg(
            short,
            long,
            help = "Install even when the installed version is current"
        )]
        force: bool,
    },
    #[command(about = "Update Discord if outdated; installs it when missing")]
    Update {
        #[arg(
            short,
            long,
            help = "Install even when the installed version is current"
        )]
        force: bool,
    },
    #[command(about = "Manage a systemd timer for automatic Discord updates")]
    Timer {
        #[command(subcommand)]
        command: TimerCommand,
    },
}

#[derive(Debug, Subcommand)]
enum TimerCommand {
    #[command(about = "Install and enable the automatic update timer")]
    Install {
        #[arg(
            long,
            default_value = "daily",
            help = "systemd OnCalendar expression for the update timer"
        )]
        on_calendar: String,
    },
    #[command(about = "Disable and remove the automatic update timer")]
    Uninstall,
}

#[derive(Debug, Clone)]
struct LatestRelease {
    version: String,
    download_url: Url,
}

#[derive(Debug)]
enum InstallState {
    Missing,
    Current(String),
    Outdated {
        installed: String,
        latest: String,
    },
    NewerThanRemote {
        installed: String,
        latest: String,
    },
    Forced {
        installed: Option<String>,
        latest: String,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let command = cli.command.unwrap_or(Commands::Status);
    let client = http_client()?;

    match command {
        Commands::Status => {
            let latest = latest_release(&client, &cli.source_url)?;
            print_status(&latest)?;
        }
        Commands::Download { output } => {
            let latest = latest_release(&client, &cli.source_url)?;
            let output =
                output.unwrap_or_else(|| PathBuf::from(format!("discord-{}.deb", latest.version)));
            download_release(&client, &latest, &output)?;
            validate_deb(&output, Some(&latest.version))?;
            println!("Saved {}", output.display());
        }
        Commands::Install { force } | Commands::Update { force } => {
            let latest = latest_release(&client, &cli.source_url)?;
            sync_discord(&client, &latest, force, cli.yes, cli.dry_run)?;
        }
        Commands::Timer { command } => match command {
            TimerCommand::Install { on_calendar } => install_timer(&on_calendar, cli.dry_run)?,
            TimerCommand::Uninstall => uninstall_timer(cli.dry_run)?,
        },
    }

    Ok(())
}

fn http_client() -> Result<Client> {
    Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(300))
        .redirect(Policy::none())
        .build()
        .context("failed to build HTTP client")
}

fn latest_release(client: &Client, source_url: &str) -> Result<LatestRelease> {
    let source = Url::parse(source_url).context("invalid Discord download URL")?;
    let download_url = resolve_download_url(client, source)?;
    let version = parse_discord_version(&download_url)
        .ok_or_else(|| anyhow!("could not parse Discord version from {}", download_url))?;

    Ok(LatestRelease {
        version,
        download_url,
    })
}

fn resolve_download_url(client: &Client, source: Url) -> Result<Url> {
    if let Some(url) = redirect_location(client.head(source.clone()).send(), &source)? {
        return Ok(url);
    }

    if let Some(url) = redirect_location(client.get(source.clone()).send(), &source)? {
        return Ok(url);
    }

    Ok(source)
}

fn redirect_location(
    response: reqwest::Result<reqwest::blocking::Response>,
    source: &Url,
) -> Result<Option<Url>> {
    let response = response.context("failed to query Discord download endpoint")?;
    let status = response.status();

    if status.is_redirection() {
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .ok_or_else(|| anyhow!("Discord returned {status} without a Location header"))?
            .to_str()
            .context("Discord returned a non-UTF-8 Location header")?;

        return source
            .join(location)
            .map(Some)
            .context("Discord returned an invalid redirect Location");
    }

    if status == StatusCode::OK {
        return Ok(None);
    }

    bail!("Discord download endpoint returned HTTP {status}");
}

fn parse_discord_version(url: &Url) -> Option<String> {
    let segments = url.path_segments()?.collect::<Vec<_>>();

    for segment in &segments {
        if let Some(version) = segment
            .strip_prefix("discord-")
            .and_then(|value| value.strip_suffix(".deb"))
            .filter(|value| !value.is_empty())
        {
            return Some(version.to_string());
        }
    }

    segments
        .windows(2)
        .find_map(|pair| (pair[0] == "linux").then(|| pair[1].to_string()))
        .filter(|value| !value.is_empty())
}

fn print_status(latest: &LatestRelease) -> Result<()> {
    println!("Latest Discord deb: {}", latest.version);
    println!("Download URL: {}", latest.download_url);

    match installed_discord_version()? {
        Some(installed) => {
            println!("Installed Discord: {installed}");
            if dpkg_version_lt(&installed, &latest.version)? {
                println!("Status: update available");
            } else if dpkg_version_lt(&latest.version, &installed)? {
                println!("Status: installed version is newer than the latest official deb");
            } else {
                println!("Status: current");
            }
        }
        None => {
            println!("Installed Discord: none");
            println!("Status: install available");
        }
    }

    Ok(())
}

fn sync_discord(
    client: &Client,
    latest: &LatestRelease,
    force: bool,
    yes: bool,
    dry_run: bool,
) -> Result<()> {
    let installed = installed_discord_version()?;
    let state = install_state(installed, &latest.version, force)?;

    match &state {
        InstallState::Current(version) => {
            println!("Discord {version} is already current.");
            return Ok(());
        }
        InstallState::Missing => {
            println!("Discord is not installed. Installing {}.", latest.version);
        }
        InstallState::Outdated { installed, latest } => {
            println!("Updating Discord from {installed} to {latest}.");
        }
        InstallState::NewerThanRemote { installed, latest } => {
            println!(
                "Installed Discord {installed} is newer than latest official deb {latest}; leaving it alone."
            );
            return Ok(());
        }
        InstallState::Forced { installed, latest } => match installed {
            Some(installed) => {
                println!("Force installing Discord {latest} over installed version {installed}.")
            }
            None => println!("Force installing Discord {latest}."),
        },
    }

    if dry_run {
        let target = format!("/tmp/discord-{}.deb", latest.version);
        println!(
            "Dry run: would download {} to {target}",
            latest.download_url
        );
        print_apt_install_command(Path::new(&target), yes);
        return Ok(());
    }

    let tmp = tempfile::tempdir().context("failed to create temporary directory")?;
    let deb_path = tmp.path().join(format!("discord-{}.deb", latest.version));

    download_release(client, latest, &deb_path)?;
    validate_deb(&deb_path, Some(&latest.version))?;
    apt_install(&deb_path, yes)?;

    Ok(())
}

fn install_state(installed: Option<String>, latest: &str, force: bool) -> Result<InstallState> {
    if force {
        return Ok(InstallState::Forced {
            installed,
            latest: latest.to_string(),
        });
    }

    match installed {
        None => Ok(InstallState::Missing),
        Some(installed) if dpkg_version_lt(&installed, latest)? => Ok(InstallState::Outdated {
            installed,
            latest: latest.to_string(),
        }),
        Some(installed) if dpkg_version_lt(latest, &installed)? => {
            Ok(InstallState::NewerThanRemote {
                installed,
                latest: latest.to_string(),
            })
        }
        Some(installed) => Ok(InstallState::Current(installed)),
    }
}

fn installed_discord_version() -> Result<Option<String>> {
    let output = ProcessCommand::new("dpkg-query")
        .args(["-W", "-f=${Version}", "discord"])
        .output()
        .context("failed to run dpkg-query")?;

    if !output.status.success() {
        return Ok(None);
    }

    let version = String::from_utf8(output.stdout)
        .context("dpkg-query returned non-UTF-8 output")?
        .trim()
        .to_string();

    Ok((!version.is_empty()).then_some(version))
}

fn dpkg_version_lt(left: &str, right: &str) -> Result<bool> {
    let status = ProcessCommand::new("dpkg")
        .args(["--compare-versions", left, "lt", right])
        .status()
        .context("failed to run dpkg --compare-versions")?;

    match status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        Some(code) => bail!("dpkg --compare-versions exited with status {code}"),
        None => bail!("dpkg --compare-versions was terminated by a signal"),
    }
}

fn download_release(client: &Client, latest: &LatestRelease, output: &Path) -> Result<u64> {
    println!("Downloading Discord {}...", latest.version);

    let mut response = client
        .get(latest.download_url.clone())
        .send()
        .context("failed to download Discord deb")?
        .error_for_status()
        .context("Discord deb download returned an error")?;

    let mut file =
        File::create(output).with_context(|| format!("failed to create {}", output.display()))?;
    let mut buffer = [0; 64 * 1024];
    let mut written = 0;

    loop {
        let read = response
            .read(&mut buffer)
            .context("failed while reading Discord deb download")?;
        if read == 0 {
            break;
        }
        file.write_all(&buffer[..read])
            .with_context(|| format!("failed while writing {}", output.display()))?;
        written += read as u64;
    }

    file.flush()
        .with_context(|| format!("failed to flush {}", output.display()))?;

    println!("Downloaded {written} bytes to {}", output.display());
    Ok(written)
}

fn validate_deb(path: &Path, expected_version: Option<&str>) -> Result<()> {
    let package = deb_field(path, "Package")?;
    if package.trim() != "discord" {
        bail!("downloaded deb package is {package:?}, expected \"discord\"");
    }

    let version = deb_field(path, "Version")?;
    if let Some(expected_version) = expected_version
        && version.trim() != expected_version
    {
        bail!(
            "downloaded deb version is {}, expected {}",
            version.trim(),
            expected_version
        );
    }

    Ok(())
}

fn deb_field(path: &Path, field: &str) -> Result<String> {
    let output = ProcessCommand::new("dpkg-deb")
        .args([OsStr::new("--field"), path.as_os_str(), OsStr::new(field)])
        .output()
        .with_context(|| format!("failed to inspect {}", path.display()))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("dpkg-deb failed for {}: {}", path.display(), stderr.trim());
    }

    String::from_utf8(output.stdout).context("dpkg-deb returned non-UTF-8 output")
}

fn apt_install(path: &Path, yes: bool) -> Result<()> {
    let (program, args) = apt_install_command(path, yes);
    print_command(&program, &args);

    let status = ProcessCommand::new(&program)
        .args(&args)
        .status()
        .context("failed to run apt install")?;

    if !status.success() {
        bail!("apt install failed with status {status}");
    }

    Ok(())
}

fn print_apt_install_command(path: &Path, yes: bool) {
    let (program, args) = apt_install_command(path, yes);
    print_command(&program, &args);
}

fn apt_install_command(path: &Path, yes: bool) -> (OsString, Vec<OsString>) {
    let mut args = Vec::new();
    args.push(OsString::from("-o"));
    args.push(OsString::from("DPkg::Lock::Timeout=120"));
    args.push(OsString::from("install"));
    if yes {
        args.push(OsString::from("-y"));
    }
    args.push(path.as_os_str().to_os_string());

    privileged_command("apt", args)
}

fn install_timer(on_calendar: &str, dry_run: bool) -> Result<()> {
    let current_exe = env::current_exe().context("failed to resolve current executable path")?;
    let tmp =
        tempfile::tempdir().context("failed to create temporary directory for systemd units")?;
    let service_path = tmp.path().join("discord-deb-updater.service");
    let timer_path = tmp.path().join("discord-deb-updater.timer");

    fs::write(&service_path, service_unit())
        .context("failed to write temporary systemd service")?;
    fs::write(&timer_path, timer_unit(on_calendar))
        .context("failed to write temporary systemd timer")?;

    run_privileged(
        "install",
        vec![
            OsString::from("-Dm755"),
            current_exe.into_os_string(),
            OsString::from("/usr/local/bin/discord-deb"),
        ],
        dry_run,
    )?;
    run_privileged(
        "install",
        vec![
            OsString::from("-Dm644"),
            service_path.as_os_str().to_os_string(),
            OsString::from("/etc/systemd/system/discord-deb-updater.service"),
        ],
        dry_run,
    )?;
    run_privileged(
        "install",
        vec![
            OsString::from("-Dm644"),
            timer_path.as_os_str().to_os_string(),
            OsString::from("/etc/systemd/system/discord-deb-updater.timer"),
        ],
        dry_run,
    )?;
    run_privileged("systemctl", vec![OsString::from("daemon-reload")], dry_run)?;
    run_privileged(
        "systemctl",
        vec![
            OsString::from("enable"),
            OsString::from("--now"),
            OsString::from("discord-deb-updater.timer"),
        ],
        dry_run,
    )?;

    if dry_run {
        println!("Dry run: automatic Discord update timer would be installed.");
    } else {
        println!("Automatic Discord update timer installed.");
    }
    Ok(())
}

fn uninstall_timer(dry_run: bool) -> Result<()> {
    run_privileged(
        "systemctl",
        vec![
            OsString::from("disable"),
            OsString::from("--now"),
            OsString::from("discord-deb-updater.timer"),
        ],
        dry_run,
    )?;
    run_privileged(
        "rm",
        vec![
            OsString::from("-f"),
            OsString::from("/etc/systemd/system/discord-deb-updater.service"),
            OsString::from("/etc/systemd/system/discord-deb-updater.timer"),
        ],
        dry_run,
    )?;
    run_privileged("systemctl", vec![OsString::from("daemon-reload")], dry_run)?;

    if dry_run {
        println!("Dry run: automatic Discord update timer would be removed.");
    } else {
        println!("Automatic Discord update timer removed.");
    }
    Ok(())
}

fn service_unit() -> &'static str {
    "[Unit]\n\
Description=Update Discord deb package\n\
Wants=network-online.target\n\
After=network-online.target\n\
\n\
[Service]\n\
Type=oneshot\n\
ExecStart=/usr/local/bin/discord-deb update -y\n"
}

fn timer_unit(on_calendar: &str) -> String {
    format!(
        "[Unit]\n\
Description=Run Discord deb updater\n\
\n\
[Timer]\n\
OnCalendar={on_calendar}\n\
Persistent=true\n\
RandomizedDelaySec=30min\n\
\n\
[Install]\n\
WantedBy=timers.target\n"
    )
}

fn run_privileged(program: &str, args: Vec<OsString>, dry_run: bool) -> Result<()> {
    let (program, args) = privileged_command(program, args);
    print_command(&program, &args);

    if dry_run {
        return Ok(());
    }

    let status = ProcessCommand::new(&program)
        .args(&args)
        .status()
        .with_context(|| format!("failed to run {}", program.to_string_lossy()))?;

    if !status.success() {
        bail!("{} failed with status {status}", program.to_string_lossy());
    }

    Ok(())
}

fn privileged_command(program: &str, args: Vec<OsString>) -> (OsString, Vec<OsString>) {
    if running_as_root() {
        return (OsString::from(program), args);
    }

    let mut sudo_args = Vec::with_capacity(args.len() + 1);
    sudo_args.push(OsString::from(program));
    sudo_args.extend(args);

    (OsString::from("sudo"), sudo_args)
}

fn running_as_root() -> bool {
    ProcessCommand::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .is_some_and(|uid| uid.trim() == "0")
}

fn print_command(program: &OsStr, args: &[OsString]) {
    let mut stderr = io::stderr().lock();
    let _ = write!(stderr, "Running:");
    let _ = write!(stderr, " {}", display_arg(program));
    for arg in args {
        let _ = write!(stderr, " {}", display_arg(arg));
    }
    let _ = writeln!(stderr);
}

fn display_arg(arg: &OsStr) -> String {
    let value = arg.to_string_lossy();
    if value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '=' | ':'))
    {
        value.into_owned()
    } else {
        format!("{value:?}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_version_from_deb_filename() {
        let url =
            Url::parse("https://stable.dl2.discordapp.net/apps/linux/1.0.139/discord-1.0.139.deb")
                .unwrap();
        assert_eq!(parse_discord_version(&url).as_deref(), Some("1.0.139"));
    }

    #[test]
    fn falls_back_to_linux_path_segment() {
        let url = Url::parse("https://stable.dl2.discordapp.net/apps/linux/1.0.140/download.deb")
            .unwrap();
        assert_eq!(parse_discord_version(&url).as_deref(), Some("1.0.140"));
    }

    #[test]
    fn builds_sudo_apt_command_for_non_root_users() {
        if running_as_root() {
            return;
        }

        let (program, args) = apt_install_command(Path::new("/tmp/discord.deb"), true);
        assert_eq!(program, OsString::from("sudo"));
        assert_eq!(
            args,
            vec![
                OsString::from("apt"),
                OsString::from("-o"),
                OsString::from("DPkg::Lock::Timeout=120"),
                OsString::from("install"),
                OsString::from("-y"),
                OsString::from("/tmp/discord.deb")
            ]
        );
    }

    #[test]
    fn timer_unit_uses_requested_calendar() {
        let unit = timer_unit("Mon..Fri 09:00");
        assert!(unit.contains("OnCalendar=Mon..Fri 09:00"));
        assert!(unit.contains("Persistent=true"));
    }
}
